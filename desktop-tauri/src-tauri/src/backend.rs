//! Port của app/server.js sang Rust. Mọi endpoint `/api/*` được gom vào một command `api`
//! nhận { method, path, body } và trả { status, body } để app.js dùng y như fetch cũ.

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};

const DEFAULT_MCP_URL: &str = "https://app.aivie.pro/api/v1/mcp";
const SONIC_URL: &str = "https://sonicvoice.pro/api";

#[derive(Clone)]
struct McpSession {
    /// "aivie" hoặc "sonic". Url/key của nhà cung cấp còn lại nằm trong stash_*.
    provider: String,
    stash_url: String,
    stash_keys: Vec<String>,
    url: String,
    /// Key chính, dùng cho mọi lệnh không tạo job (list, get_job, link…).
    api_key: String,
    /// Toàn bộ key để xoay vòng khi tạo job. AIVIE giới hạn 60 job/giờ cho MỖI key.
    keys: Vec<String>,
    protocol_version: String,
    tools: Vec<Value>,
    selected_tool: String,
    initialized: bool,
}

struct RenderJob {
    filename: String,
    full_path: PathBuf,
    /// Đã tải audio của job này chưa. Không dựa vào file có sẵn: render lại phải thay file cũ.
    downloaded: bool,
    /// Job SonicVoice tách sẵn nhiều đoạn: file đích của từng đoạn, theo thứ tự.
    clips: Vec<PathBuf>,
}

/// Lượt tạo job đã dùng của từng key (theo đuôi key), tính trong 1 giờ trượt.
#[derive(Default)]
struct Quota {
    used: HashMap<String, Vec<u64>>,
    blocked: HashMap<String, u64>,
}
const JOBS_PER_HOUR: usize = 60;
/// Chỉ dùng tới 59 rồi đổi key: chạm 60 là AIVIE khoá key đó trọn 1 giờ.
const JOBS_USABLE: usize = 59;

pub struct Backend {
    session: Mutex<McpSession>,
    quota: Mutex<Quota>,
    render_jobs: Mutex<HashMap<String, RenderJob>>,
    logs: Mutex<Vec<String>>,
    pub data_dir: PathBuf,
    pub output_dir: PathBuf,
    pub ffmpeg: PathBuf,
    client: reqwest::Client,
}

#[derive(Deserialize)]
pub struct ApiRequest {
    path: String,
    #[serde(default)]
    body: Value,
}

type ApiResult = Result<Value, String>;

impl Backend {
    pub fn new(app: &AppHandle) -> Self {
        let data_dir = app.path().app_data_dir().unwrap_or_else(|_| PathBuf::from("data"));
        let output_dir = app
            .path()
            .document_dir()
            .map(|d| d.join("NaturalVoice"))
            .unwrap_or_else(|_| PathBuf::from("output"));
        let resource_dir = app.path().resource_dir().unwrap_or_else(|_| PathBuf::from("."));
        let candidates = [
            resource_dir.join("resources").join("ffmpeg.exe"),
            resource_dir.join("ffmpeg.exe"),
        ];
        let ffmpeg = candidates.iter().find(|p| p.exists()).cloned().unwrap_or(candidates[0].clone());
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&output_dir);

        let mut session = McpSession {
            provider: "aivie".into(),
            stash_url: SONIC_URL.into(),
            stash_keys: vec![],
            url: DEFAULT_MCP_URL.into(),
            api_key: String::new(),
            keys: vec![],
            protocol_version: "2024-11-05".into(),
            tools: vec![],
            selected_tool: String::new(),
            initialized: false,
        };
        let mut quota = Quota::default();
        if let Ok(text) = std::fs::read_to_string(data_dir.join("local-config.json")) {
            if let Ok(cfg) = serde_json::from_str::<Value>(&text) {
                if let Some(u) = cfg.get("mcpUrl").and_then(Value::as_str) {
                    session.url = u.into();
                }
                if let Some(k) = cfg.get("apiKey").and_then(Value::as_str) {
                    session.api_key = k.into();
                }
                if let Some(arr) = cfg.get("apiKeys").and_then(Value::as_array) {
                    session.keys = arr.iter().filter_map(Value::as_str).filter(|k| !k.is_empty()).map(String::from).collect();
                }
                if session.keys.is_empty() && !session.api_key.is_empty() {
                    session.keys = vec![session.api_key.clone()];
                }
                if let Some(first) = session.keys.first() {
                    session.api_key = first.clone();
                }
                if let Some(p) = cfg.get("provider").and_then(Value::as_str).filter(|p| *p == "sonic") {
                    session.provider = p.into();
                    session.stash_url = DEFAULT_MCP_URL.into();
                }
                if let Some(u) = cfg.get("stashUrl").and_then(Value::as_str).filter(|u| !u.is_empty()) {
                    session.stash_url = u.into();
                }
                if let Some(arr) = cfg.get("stashKeys").and_then(Value::as_array) {
                    session.stash_keys = arr.iter().filter_map(Value::as_str).filter(|k| !k.is_empty()).map(String::from).collect();
                }
                quota = load_quota(&cfg);
            }
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .expect("reqwest client");
        Self {
            session: Mutex::new(session),
            quota: Mutex::new(quota),
            render_jobs: Mutex::new(HashMap::new()),
            logs: Mutex::new(vec![]),
            data_dir,
            output_dir,
            ffmpeg,
            client,
        }
    }

    /// File log của một ngày: Documents\NaturalVoice\logs\NaturalVoice-YYYY-MM-DD.log
    fn log_file_path(&self, date: &str) -> Result<PathBuf, String> {
        let ok = date.len() == 10 && date.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() });
        if !ok {
            return Err("Ngày của file log không hợp lệ.".into());
        }
        let dir = self.output_dir.join("logs");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir.join(format!("NaturalVoice-{date}.log")))
    }

    fn config_path(&self) -> PathBuf {
        self.data_dir.join("local-config.json")
    }

    fn log(&self, msg: impl AsRef<str>) {
        let line = format!("[{}] {}", chrono_time(), msg.as_ref());
        let mut logs = self.logs.lock().unwrap();
        logs.push(line);
        if logs.len() > 500 {
            logs.remove(0);
        }
    }

    fn save_config(&self) -> Result<(), String> {
        let s = self.session.lock().unwrap().clone();
        let (used, blocked) = {
            let q = self.quota.lock().unwrap();
            (json!(q.used), json!(q.blocked))
        };
        let v = json!({ "provider": s.provider, "stashUrl": s.stash_url, "stashKeys": s.stash_keys, "mcpUrl": s.url, "apiKey": s.api_key, "apiKeys": s.keys, "usage": used, "blocked": blocked });
        // Ghi file tạm rồi đổi tên: tắt ngang lúc ghi không làm hỏng file đang chứa key.
        let path = self.config_path();
        let tmp = path.with_extension("json.tmp");
        static SAVING: Mutex<()> = Mutex::new(()); // nhiều job song song cùng lưu: mỗi lần một người ghi
        let _guard = SAVING.lock().unwrap();
        std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    // ---------- MCP ----------

    async fn mcp_request(&self, method: &str, params: Value) -> ApiResult {
        let key = self.session.lock().unwrap().api_key.clone();
        self.mcp_request_key(&key, method, params).await
    }

    async fn mcp_request_key(&self, key: &str, method: &str, params: Value) -> ApiResult {
        if self.session.lock().unwrap().provider == "sonic" {
            return self.sonic_request(key, method, params).await;
        }
        let url = self.session.lock().unwrap().url.clone();
        let key = key.to_string();
        let payload = json!({
            "jsonrpc": "2.0",
            "id": format!("{}-{}", now_ms(), rand_suffix()),
            "method": method,
            "params": params
        });
        let mut req = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if !key.is_empty() {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        let resp = req.json(&payload).send().await.map_err(|e| format!("MCP request lỗi: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            let mut message: String = text.chars().take(600).collect();
            if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                if let Some(m) = parsed.get("message").or(parsed.get("error")).and_then(Value::as_str) {
                    message = m.into();
                }
            }
            return Err(format!("MCP HTTP {}: {}", status.as_u16(), message));
        }
        let body: Value = if text.trim_start().starts_with("event:") || text.contains("\ndata:") {
            match text.lines().find(|l| l.starts_with("data:")) {
                Some(line) => serde_json::from_str(line[5..].trim()).map_err(|e| e.to_string())?,
                None => json!({}),
            }
        } else if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).map_err(|e| format!("JSON lỗi: {e}"))?
        };
        if let Some(err) = body.get("error") {
            return Err(err.get("message").and_then(Value::as_str).map(String::from).unwrap_or_else(|| err.to_string()));
        }
        if body.pointer("/result/isError").and_then(Value::as_bool) == Some(true) {
            return Err(body
                .pointer("/result/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("AIVIE trả lỗi không xác định.")
                .into());
        }
        Ok(body.get("result").cloned().unwrap_or(body))
    }

    async fn sonic(&self, key: &str, method: &str, path: &str, body: Option<Value>) -> ApiResult {
        let base = self.session.lock().unwrap().url.trim_end_matches('/').to_string();
        let mut req = match method { "POST" => self.client.post(format!("{base}{path}")), "DELETE" => self.client.delete(format!("{base}{path}")), _ => self.client.get(format!("{base}{path}")) };
        req = req.header("X-API-Key", key);
        if let Some(b) = body { req = req.json(&b); }
        // GET không đổi dữ liệu nên an toàn để thử lại khi Cloudflare báo 502/503/504 thoáng qua.
        let mut resp = req.try_clone();
        let mut sent = req.send().await;
        for wait in [2u64, 4] {
            let bad = matches!(&sent, Ok(r) if matches!(r.status().as_u16(), 502 | 503 | 504));
            match (bad && method == "GET", resp.take()) {
                (true, Some(again)) => { tokio::time::sleep(Duration::from_secs(wait)).await; resp = again.try_clone(); sent = again.send().await; }
                _ => break,
            }
        }
        let resp = sent.map_err(|e| format!("Sonic request lỗi: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({ "raw": text.chars().take(600).collect::<String>() }));
        if !status.is_success() {
            let m = v.get("detail").or(v.get("error")).or(v.get("message")).map(value_to_string).unwrap_or_else(|| v.to_string());
            let hint = match status.as_u16() {
                402 => " (không đủ ký tự trong tài khoản SonicVoice)",
                422 if m.contains("Không tìm thấy giọng") => " (voice này không có trong SonicVoice: bấm Tìm và chọn voice từ SonicVoice)",
                _ => "",
            };
            return Err(format!("Sonic HTTP {}: {}{}", status.as_u16(), m, hint));
        }
        Ok(v)
    }

    /// Tạo job Sonic. Lỗi 502/503/504 (Cloudflare) có thể xảy ra dù Sonic đã nhận job: chờ rồi tìm job mới cùng tiêu đề
    /// trước khi tạo lại, để không tạo trùng và bị trừ ký tự hai lần.
    async fn sonic_create(&self, key: &str, body: Value, title: &str) -> ApiResult {
        let ids = |v: &Value| -> Vec<String> {
            v.get("items").and_then(Value::as_array).into_iter().flatten().filter_map(|j| j.get("id").and_then(Value::as_str).map(String::from)).collect()
        };
        let before = if title.is_empty() { vec![] } else { ids(&self.sonic(key, "GET", "/v1/tts/jobs?limit=20", None).await.unwrap_or(json!({}))) };
        let mut last = String::new();
        for attempt in 0..4u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(3 * attempt)).await;
                if !title.is_empty() {
                    if let Ok(v) = self.sonic(key, "GET", "/v1/tts/jobs?limit=20", None).await {
                        let found = v.get("items").and_then(Value::as_array).into_iter().flatten()
                            .find(|j| j.get("title").and_then(Value::as_str) == Some(title) && j.get("id").and_then(Value::as_str).map(|i| !before.iter().any(|b| b == i)).unwrap_or(false));
                        if let Some(j) = found {
                            self.log(format!("Sonic đã nhận job {title} dù báo lỗi, dùng lại job đó."));
                            return Ok(j.clone());
                        }
                    }
                }
            }
            match self.sonic(key, "POST", "/v1/tts/jobs", Some(body.clone())).await {
                Err(e) if ["HTTP 502", "HTTP 503", "HTTP 504"].iter().any(|c| e.contains(c)) => {
                    self.log(format!("Sonic lỗi tạm ({e}), thử lại {}/3.", attempt + 1));
                    last = e;
                }
                other => return other,
            }
        }
        Err(last)
    }

    /// Trả lời các lệnh MCP kiểu AIVIE bằng REST của SonicVoice.
    async fn sonic_request(&self, key: &str, method: &str, params: Value) -> ApiResult {
        match method {
            "initialize" => { self.sonic(key, "GET", "/v1/me/balance", None).await?; Ok(json!({ "protocolVersion": "sonic" })) }
            "tools/list" => Ok(json!({ "tools": [{ "name": "create_tts_job", "description": "SonicVoice text to speech" }] })),
            _ => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let a = params.get("arguments").cloned().unwrap_or(json!({}));
                let s = |k: &str| a.get(k).map(value_to_string).unwrap_or_default();
                let enc = |v: &str| v.replace('%', "%25").replace('&', "%26").replace(' ', "%20").replace('#', "%23").replace('?', "%3F");
                let data = match name {
                    "get_balance" => {
                        let b = self.sonic(key, "GET", "/v1/me/balance", None).await?;
                        json!({ "balance": b.get("available_chars").cloned().unwrap_or(Value::Null) })
                    }
                    "list_voices" | "search_voice_library" => {
                        let mut q = format!("/v1/voices?provider=eleven&limit={}", a.get("page_size").and_then(Value::as_u64).unwrap_or(30).min(200));
                        if !s("search").is_empty() { q += &format!("&q={}", enc(&s("search"))); }
                        if !s("language").is_empty() { q += &format!("&language={}", enc(&s("language"))); }
                        let v = self.sonic(key, "GET", &q, None).await?;
                        let voices: Vec<Value> = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().map(|x| json!({
                            "id": x.get("id"), "name": x.get("name"), "language": x.get("language"), "gender": x.get("gender"),
                            "models": ["eleven_v4", "eleven_v4_turbo", "eleven_v3", "eleven_multilingual_v2", "eleven_flash_v2_5", "eleven_turbo_v2_5"]
                        })).collect();
                        json!({ "voices": voices, "total": v.get("total").cloned().unwrap_or(json!(voices.len())), "has_more": false })
                    }
                    "add_library_voice" => json!({ "ok": true }),
                    "estimate_tts" => json!({ "credits": s("text").chars().count() }),
                    "cancel_job" => { let _ = self.sonic(key, "DELETE", &format!("/v1/tts/jobs/{}", enc(&s("job_id"))), None).await; json!({ "ok": true }) }
                    "create_tts_job" => {
                        let model = s("model").trim_start_matches("el_").trim_start_matches("dv_").trim_end_matches("_b").to_string();
                        if model.starts_with("minimax_") { return Err("SonicVoice chỉ chạy model Eleven trong app này. Chọn model Eleven.".into()); }
                        let vp = a.get("voice_params").cloned().unwrap_or(json!({}));
                        let mut body = json!({ "kind": "single", "provider": "eleven", "text": s("text"), "voice_id": s("voice"),
                            "model": if model.is_empty() { "eleven_v4".to_string() } else { model } });
                        // Cả file một lần gọi: Sonic tự tách thành từng đoạn, mỗi đoạn một file (như nút "Tách văn bản" trên web).
                        if let Some(t) = a.get("texts").filter(|t| t.is_array()) {
                            body["kind"] = json!("batch");
                            body["texts"] = t.clone();
                            body.as_object_mut().unwrap().remove("text");
                        }
                        if let Some(l) = vp.get("language").and_then(Value::as_str).filter(|l| !l.is_empty()) { body["language"] = json!(l); }
                        if let Some(sp) = vp.get("speed") { body["speed"] = sp.clone(); }
                        let title = s("title");
                        if !title.is_empty() { body["title"] = json!(title); }
                        let r = self.sonic_create(key, body, &title).await?;
                        json!({ "job_id": r.get("id").cloned().unwrap_or(Value::Null), "status": sonic_status(&r) })
                    }
                    "create_lines_job" => return Err("SonicVoice không có kiểu cả file trong 1 job. Chọn create_tts_job.".into()),
                    "get_job" => {
                        let mut r = self.sonic(key, "GET", &format!("/v1/tts/jobs/{}", enc(&s("job_id"))), None).await?;
                        r["status"] = json!(sonic_status(&r));
                        r
                    }
                    "list_jobs" => {
                        let v = self.sonic(key, "GET", "/v1/tts/jobs?limit=100", None).await?;
                        let jobs: Vec<Value> = v.get("items").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().map(|mut j| { j["status"] = json!(sonic_status(&j)); j }).collect();
                        json!({ "jobs": jobs })
                    }
                    "get_audio_link" => {
                        let r = self.sonic(key, "GET", &format!("/v1/tts/jobs/{}", enc(&s("job_id"))), None).await?;
                        if sonic_status(&r) != "completed" { return Err("Audio chưa sẵn sàng (not_ready).".into()); }
                        let base = self.session.lock().unwrap().url.trim_end_matches('/').to_string();
                        json!({ "url": format!("{base}/v1/tts/jobs/{}/audio", enc(&s("job_id"))) })
                    }
                    other => return Err(format!("Bản Sonic chưa hỗ trợ lệnh {other}.")),
                };
                Ok(json!({ "structuredContent": data }))
            }
        }
    }

    async fn call_tool(&self, name: &str, args: Value) -> ApiResult {
        if name.starts_with("create_") {
            return self.create_with_rotation(name, args).await;
        }
        self.mcp_request("tools/call", json!({ "name": name, "arguments": args })).await
    }

    // ---------- Xoay vòng key + đếm hạn mức 60 job/giờ mỗi key ----------

    /// Chọn key còn lượt và giữ chỗ luôn (để nhiều job song song không cùng lấy lượt cuối).
    /// Hết lượt ở mọi key thì trả về số giây cần chờ.
    fn is_sonic(&self) -> bool {
        self.session.lock().unwrap().provider == "sonic"
    }

    /// Sonic: job thuộc về key tạo ra nó, nên chỉ dùng key đầu (hỏi trạng thái và tải audio cũng bằng key đó); không có hạn 60 job/giờ.
    fn reserve_key(&self) -> Result<String, u64> {
        let keys = self.session.lock().unwrap().keys.clone();
        let now = now_s();
        let mut q = self.quota.lock().unwrap();
        if self.is_sonic() {
            let key = keys.first().ok_or(60u64)?;
            let until = q.blocked.get(&key_label(key)).copied().unwrap_or(0);
            return if until > now { Err(until - now + 1) } else { Ok(key.clone()) };
        }
        let mut wait = u64::MAX;
        for key in &keys {
            let label = key_label(key);
            let blocked_until = q.blocked.get(&label).copied().unwrap_or(0);
            let used = q.used.entry(label.clone()).or_default();
            used.retain(|t| now.saturating_sub(*t) < 3600);
            if blocked_until > now {
                wait = wait.min(blocked_until - now);
                continue;
            }
            if used.len() < JOBS_USABLE {
                used.push(now);
                return Ok(key.clone());
            }
            let oldest = used.iter().min().copied().unwrap_or(now);
            wait = wait.min((oldest + 3600).saturating_sub(now));
        }
        Err(if wait == u64::MAX { 60 } else { wait + 1 })
    }

    fn release_key(&self, key: &str) {
        if self.is_sonic() {
            return;
        }
        let mut q = self.quota.lock().unwrap();
        if let Some(v) = q.used.get_mut(&key_label(key)) {
            v.pop();
        }
    }

    fn block_key(&self, key: &str, secs: u64) {
        let mut q = self.quota.lock().unwrap();
        q.blocked.insert(key_label(key), now_s() + secs.clamp(10, 3600));
    }

    async fn create_with_rotation(&self, name: &str, args: Value) -> ApiResult {
        if self.session.lock().unwrap().keys.is_empty() {
            return Err("Chưa có API key. Hãy dán key và bấm Lưu key.".into());
        }
        loop {
            let key = match self.reserve_key() {
                Ok(k) => k,
                Err(wait) => {
                    let _ = self.save_config();
                    return Err(format!("Mọi API key đã hết lượt tạo job trong giờ này. Thử lại sau {wait} giây."));
                }
            };
            match self.mcp_request_key(&key, "tools/call", json!({ "name": name, "arguments": args.clone() })).await {
                Ok(v) => {
                    let _ = self.save_config();
                    return Ok(v);
                }
                Err(e) if is_rate_limit(&e) => {
                    // AIVIE đếm cả job tạo từ nơi khác bằng key này: khoá key theo thời gian họ báo, thử key kế tiếp.
                    self.release_key(&key);
                    let secs = parse_retry_secs(&e).unwrap_or(if self.is_sonic() { 60 } else { 3600 });
                    self.block_key(&key, secs);
                    let _ = self.save_config();
                    self.log(format!("Key {} hết lượt (AIVIE báo chờ {secs} giây), chuyển key khác.", key_label(&key)));
                }
                Err(e) if e.contains("HTTP 401") => {
                    // Key sai hoặc đã thu hồi: bỏ qua key này 1 giờ, dùng key khác.
                    self.release_key(&key);
                    self.block_key(&key, 3600);
                    let _ = self.save_config();
                    self.log(format!("Key {} không hợp lệ hoặc đã thu hồi, bỏ qua.", key_label(&key)));
                }
                Err(e) => {
                    // AIVIE vẫn tính lượt cho lần tạo job bị từ chối (vd model_v2_only), nên chỉ trả lượt khi chưa tới được AIVIE.
                    if !reached_aivie(&e) {
                        self.release_key(&key);
                    }
                    let _ = self.save_config();
                    return Err(e);
                }
            }
        }
    }

    fn quota_json(&self) -> Value {
        let mut keys = self.session.lock().unwrap().keys.clone();
        if self.is_sonic() {
            keys.truncate(1);
        }
        let now = now_s();
        let mut q = self.quota.lock().unwrap();
        let mut list = vec![];
        let mut used_total = 0usize;
        let mut free_total = 0usize;
        for key in &keys {
            let label = key_label(key);
            let blocked_for = q.blocked.get(&label).copied().unwrap_or(0).saturating_sub(now);
            let used = q.used.entry(label.clone()).or_default();
            used.retain(|t| now.saturating_sub(*t) < 3600);
            let n = if blocked_for > 0 { JOBS_USABLE } else { used.len().min(JOBS_USABLE) };
            used_total += n;
            free_total += JOBS_USABLE - n;
            list.push(json!({ "label": label, "used": n, "limit": JOBS_PER_HOUR, "usable": JOBS_USABLE, "blockedFor": blocked_for }));
        }
        json!({ "keys": list, "keyCount": keys.len(), "used": used_total, "total": keys.len() * JOBS_USABLE, "free": free_total })
    }

    async fn initialize(&self, url: Option<String>, api_key: Option<String>) -> ApiResult {
        {
            let mut s = self.session.lock().unwrap();
            if let Some(u) = url.filter(|u| !u.is_empty()) {
                s.url = u;
            }
            if let Some(k) = api_key.filter(|k| !k.trim().is_empty()) {
                let keys = parse_keys(&k);
                if let Some(first) = keys.first() {
                    s.api_key = first.clone();
                    s.keys = keys;
                }
            }
            s.initialized = false;
            s.tools.clear();
            s.selected_tool.clear();
        }
        let pv = self.session.lock().unwrap().protocol_version.clone();
        let init = self
            .mcp_request(
                "initialize",
                json!({ "protocolVersion": pv, "capabilities": {}, "clientInfo": { "name": "naturalvoice-desktop", "version": "1.0.0" } }),
            )
            .await?;
        let listed = self.mcp_request("tools/list", json!({})).await?;
        let tools = listed.get("tools").and_then(Value::as_array).cloned().unwrap_or_default();
        let selected = pick_default_tool(&tools);
        let url_out;
        {
            let mut s = self.session.lock().unwrap();
            s.initialized = true;
            if let Some(v) = init.get("protocolVersion").and_then(Value::as_str) {
                s.protocol_version = v.into();
            }
            s.tools = tools.clone();
            s.selected_tool = selected.clone();
            url_out = s.url.clone();
        }
        self.save_config()?;
        let quota = self.quota_json();
        Ok(json!({ "init": init, "tools": tools, "selectedTool": selected, "url": url_out, "keyCount": quota["keyCount"], "quota": quota }))
    }

    async fn resolve_voice_id(&self, voice: &str) -> Result<String, String> {
        let value = voice.trim();
        if value.is_empty() {
            return Ok(value.into());
        }
        let id_re = Regex::new(r"^[A-Za-z0-9_-]{20,64}$").unwrap();
        if id_re.is_match(value) {
            return Ok(value.into());
        }
        let listed = self.call_tool("list_voices", json!({ "search": value, "page_size": 10 })).await?;
        let data = content_json(&listed);
        let voices = data.get("voices").and_then(Value::as_array).cloned().unwrap_or_default();
        let exact = voices.iter().find(|v| {
            v.get("name").and_then(Value::as_str).map(|n| n.trim().eq_ignore_ascii_case(value)).unwrap_or(false)
        });
        Ok(exact
            .or(voices.first())
            .and_then(|v| v.get("id").and_then(Value::as_str))
            .unwrap_or(value)
            .into())
    }


    fn mark_downloaded(&self, job_id: &str) {
        if let Some(j) = self.render_jobs.lock().unwrap().get_mut(job_id) {
            j.downloaded = true;
        }
    }

    /// Job Sonic đã tách đoạn: tải từng đoạn về đúng file clip (theo thứ tự đoạn).
    /// Trả về chỉ số các đoạn Sonic không tạo được (job partial); đoạn xong vẫn được ghi.
    async fn download_job_clips(&self, job_id: &str, clips: &[PathBuf]) -> Result<Vec<usize>, String> {
        let key = self.session.lock().unwrap().api_key.clone();
        let base = self.session.lock().unwrap().url.trim_end_matches('/').to_string();
        let job = self.sonic(&key, "GET", &format!("/v1/tts/jobs/{job_id}"), None).await?;
        let mut items = job.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        items.sort_by_key(|it| it.get("index").and_then(Value::as_u64).unwrap_or(u64::MAX));
        if items.len() < clips.len() {
            return Err(format!("not_ready: Sonic mới trả {}/{} đoạn.", items.len(), clips.len()));
        }
        let partial = job.get("status").and_then(Value::as_str) == Some("partial");
        let mut failed = vec![];
        let mut bytes_all = vec![];
        for (i, path) in clips.iter().enumerate() {
            if partial && items[i].get("status").and_then(Value::as_str) != Some("done") { failed.push(i); continue; }
            let url = items[i].get("artifact_url").and_then(Value::as_str).ok_or("not_ready: đoạn chưa có file.")?;
            let resp = self.client.get(format!("{base}{url}")).header("X-API-Key", &key).send().await.map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("Download đoạn {} HTTP {}", i + 1, resp.status().as_u16()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
            if bytes.is_empty() {
                return Err(format!("Đoạn {} tải về rỗng.", i + 1));
            }
            bytes_all.push((path.clone(), bytes));
        }
        // Tải đủ mới ghi: lỗi giữa chừng không để lại bộ clip nửa cũ nửa mới.
        for (path, bytes) in bytes_all {
            if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            let tmp = path.with_extension("mp3.part");
            std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &path).map_err(|e| { let _ = std::fs::remove_file(&tmp); e.to_string() })?;
        }
        Ok(failed)
    }

    async fn download_job_audio(&self, job_id: &str, full_path: &Path) -> Result<String, String> {
        let link = self.call_tool("get_audio_link", json!({ "job_id": job_id, "format": "mp3" })).await?;
        let data = content_json(&link);
        let url = ["url", "download_url", "link", "audio_url"]
            .iter()
            .find_map(|k| data.get(*k).and_then(Value::as_str))
            .ok_or("AIVIE không trả download URL.")?
            .to_string();
        let mut dl = self.client.get(&url);
        if self.session.lock().unwrap().provider == "sonic" {
            dl = dl.header("X-API-Key", self.session.lock().unwrap().api_key.clone());
        }
        let resp = dl.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Download audio HTTP {}", resp.status().as_u16()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if bytes.is_empty() {
            return Err("Audio tải về rỗng.".into());
        }
        // Ghi ra file tạm rồi mới thay file cũ, lỗi giữa chừng không làm mất clip đang có.
        let tmp = full_path.with_extension("mp3.part");
        std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
        if let Err(e) = std::fs::rename(&tmp, full_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        Ok(url)
    }

    async fn prepare_tts(&self, body: &Value) -> Result<(Value, PathBuf, String), String> {
        let output_folder = body.get("outputFolder").and_then(Value::as_str).unwrap_or("single-import");
        let target_dir = self.resolve_target_directory(if output_folder.is_empty() { "single-import" } else { output_folder });
        let clip = body
            .get("clipNumber")
            .map(value_to_string)
            .filter(|s| !s.is_empty())
            .or_else(|| body.get("fileBaseName").and_then(Value::as_str).map(String::from).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "1".into());
        let filename = format!("{}.mp3", safe_name(&clip));
        let full_path = target_dir.join(&filename);
        std::fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;

        let mut args = body.get("args").cloned().unwrap_or(json!({}));
        let obj = args.as_object_mut().ok_or("args phải là object")?;
        let voice_in = obj
            .get("voice")
            .or(obj.get("voice_id"))
            .map(value_to_string)
            .unwrap_or_default();
        let voice = self.resolve_voice_id(&voice_in).await?;
        obj.insert("voice".into(), Value::String(voice));
        obj.remove("voice_id");
        if obj.get("title").and_then(Value::as_str).map(|t| t.is_empty()).unwrap_or(true) {
            obj.insert("title".into(), Value::String(format!("clip-{clip}")));
        }
        let model = obj.get("model").map(value_to_string).unwrap_or_default().to_lowercase();
        if let Some(vp) = obj.get_mut("voice_params").and_then(Value::as_object_mut) {
            let lang_auto = vp.get("language").and_then(Value::as_str) == Some("auto");
            if (model.contains("eleven") && self.session.lock().unwrap().provider != "sonic") || lang_auto {
                vp.remove("language");
            }
        }
        Ok((args, full_path, filename))
    }


    async fn start_render(&self, body: &Value) -> ApiResult {
        let (args, full_path, filename) = self.prepare_tts(body).await?;
        // tool: create_tts_job (từng dòng) hoặc create_lines_job (cả file trong 1 job).
        let tool = body.get("tool").and_then(Value::as_str).filter(|t| *t == "create_lines_job").unwrap_or("create_tts_job");
        let clips: Vec<PathBuf> = match body.get("clips").and_then(Value::as_array) {
            Some(parts) => {
                let dir = full_path.parent().map(Path::to_path_buf).unwrap_or_default();
                parts.iter().map(|p| dir.join(format!("{}.mp3", safe_name(&value_to_string(p))))).collect()
            }
            None => vec![],
        };
        let result = self.call_tool(tool, args).await?;
        let job_id = find_job_id(&result).ok_or("AIVIE không trả job_id.")?;
        {
            let mut jobs = self.render_jobs.lock().unwrap();
            // Render lại một clip: quên job cũ đã tải của clip đó, để tải bù không lấy nhầm bản cũ.
            jobs.retain(|_, j| !(j.downloaded && j.full_path == full_path));
            jobs.insert(job_id.clone(), RenderJob { filename: filename.clone(), full_path, downloaded: false, clips });
        }
        Ok(json!({ "jobId": job_id, "status": "queued", "filename": filename, "result": result }))
    }


    /// Hỏi trạng thái nhiều job bằng MỘT lần gọi list_jobs, để tiết kiệm hạn mức API.
    async fn poll_many(&self, ids: &[String]) -> ApiResult {
        if ids.is_empty() {
            return Ok(json!({ "jobs": {} }));
        }
        let listed = self.call_tool("list_jobs", json!({ "limit": 20 })).await?;
        let data = content_json(&listed);
        let arr = data.get("jobs").or(data.get("items")).and_then(Value::as_array).cloned()
            .or_else(|| data.as_array().cloned()).unwrap_or_default();
        let mut out = serde_json::Map::new();
        for id in ids {
            let found = arr.iter().find(|j| {
                j.get("job_id").or(j.get("id")).and_then(Value::as_str) == Some(id.as_str())
            }).cloned();
            let job = match found {
                Some(j) => j,
                None => {
                    // Job cũ không còn trong 50 job gần nhất: hỏi riêng.
                    match self.call_tool("get_job", json!({ "job_id": id })).await {
                        Ok(r) => content_json(&r),
                        Err(e) => { out.insert(id.clone(), json!({ "status": "unknown", "error": e })); continue; }
                    }
                }
            };
            let status = job_status(&job);
            if status == "completed" {
                let local = {
                    let jobs = self.render_jobs.lock().unwrap();
                    jobs.get(id).map(|j| (j.filename.clone(), j.full_path.clone(), j.downloaded, j.clips.clone()))
                };
                match local {
                    Some((filename, full_path, downloaded, clips)) => {
                        let mut failed_idx: Vec<usize> = vec![];
                        if !downloaded {
                            let got = if clips.is_empty() { self.download_job_audio(id, &full_path).await.map(|_| vec![]) } else { self.download_job_clips(id, &clips).await };
                            match got { Ok(f) => failed_idx = f, Err(e) => {
                                // AIVIE báo completed nhưng audio chưa lên CDN: chờ tiếp ở lượt poll sau.
                                if e.contains("chưa sẵn sàng") || e.contains("not_ready") || e.contains("HTTP 404") {
                                    out.insert(id.clone(), json!({ "status": "finalizing" }));
                                } else {
                                    out.insert(id.clone(), json!({ "status": "completed", "error": e }));
                                }
                                continue;
                            } }
                            self.mark_downloaded(id);
                        }
                        let duration = job.get("duration_seconds").cloned().unwrap_or(Value::Null);
                        out.insert(id.clone(), json!({ "status": "completed", "duration": duration, "saved": { "filename": filename, "fullPath": full_path, "clips": clips, "failed": failed_idx, "jobId": id } }));
                    }
                    None => { out.insert(id.clone(), json!({ "status": "completed", "error": "Không tìm thấy local render job." })); }
                }
            } else if matches!(status.as_str(), "failed" | "cancelled" | "canceled" | "interrupted") {
                let err = job.get("error").or(job.get("message")).and_then(Value::as_str).map(String::from).unwrap_or_else(|| format!("AIVIE job {status}"));
                out.insert(id.clone(), json!({ "status": status, "error": err }));
            } else {
                out.insert(id.clone(), json!({ "status": status }));
            }
        }
        Ok(json!({ "jobs": out }))
    }

    // ---------- Paths ----------

    fn resolve_target_directory(&self, output_folder: &str) -> PathBuf {
        if output_folder.is_empty() {
            return self.output_dir.clone();
        }
        let cleaned = normalize_folder_path(output_folder);
        if is_disk_path(&cleaned) {
            return resolve_folder_path(&cleaned);
        }
        let rel = safe_relative_path(&cleaned);
        if rel.as_os_str().is_empty() {
            self.output_dir.clone()
        } else {
            self.output_dir.join(rel)
        }
    }

    // ---------- Join / SRT ----------

    /// Clip đã render xong mà file không còn trên đĩa: tải lại từ job cũ (không tạo job mới) trước khi ghép.
    async fn fetch_missing_clips(&self, body: &Value) {
        let folder = body.get("outputFolder").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("single-import");
        let target_dir = self.resolve_target_directory(folder);
        for item in body.get("items").and_then(Value::as_array).into_iter().flatten() {
            let path = target_dir.join(format!("{}.mp3", safe_name(&item.get("part").map(value_to_string).unwrap_or_default())));
            if path.exists() {
                continue;
            }
            let job = downloaded_job(&self.render_jobs.lock().unwrap(), &path);
            if let Some(job_id) = job {
                // Lỗi tải thì bỏ qua: bước ghép sẽ báo "Thiếu clip".
                let _ = self.download_job_audio(&job_id, &path).await;
            }
        }
    }

    fn join_mp3_and_srt(&self, body: &Value) -> ApiResult {
        let output_folder = body.get("outputFolder").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("single-import");
        let target_dir = self.resolve_target_directory(output_folder);
        std::fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
        let parent_dir = target_dir.parent().map(Path::to_path_buf).unwrap_or(target_dir.clone());
        std::fs::create_dir_all(&parent_dir).map_err(|e| e.to_string())?;

        let mut items = body.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        items.sort_by_key(|i| i.get("part").and_then(Value::as_f64).unwrap_or(0.0) as i64);
        let base = safe_name(body.get("baseName").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("joined"));
        let clip = |i: &Value| target_dir.join(format!("{}.mp3", safe_name(&i.get("part").map(value_to_string).unwrap_or_default())));
        // Có khoảng lặng và đủ clip: ghép lại có chèn lặng, SRT theo thời lượng thật của từng clip.
        let gap = body.get("gapSeconds").and_then(Value::as_f64).filter(|g| g.is_finite() && *g >= 0.0).map(|g| g.min(60.0));
        if let Some(gap) = gap {
            let files: Vec<PathBuf> = items.iter().map(clip).collect();
            if !files.is_empty() && self.ffmpeg.exists() && files.iter().all(|p| p.exists()) {
                return self.join_with_gap(&items, &files, gap, &base, &target_dir, &parent_dir, body);
            }
        }

        // Có clip nhưng không đủ: dừng, không ghép bản thiếu lời. Chưa có clip nào thì chỉ tạo SRT.
        let missing = missing_clips(&items.iter().map(clip).collect::<Vec<_>>());
        if !missing.is_empty() {
            return Err(format!("Thiếu clip {} trong {}. Chưa ghép; render lại dòng đó rồi ghép.", missing.join(", "), target_dir.display()));
        }

        let mut cursor = 0.0f64;
        let mut srt = String::new();
        for (index, item) in items.iter().enumerate() {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let start = item.get("startTime").and_then(Value::as_str).and_then(parse_srt_time).unwrap_or(cursor);
            let duration = item.get("durationSeconds").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0);
            let end = item
                .get("endTime")
                .and_then(Value::as_str)
                .and_then(parse_srt_time)
                .unwrap_or(start + duration.unwrap_or_else(|| estimate_duration(text)));
            cursor = cursor.max(end);
            srt.push_str(&format!("{}\n{} --> {}\n{}\n\n", index + 1, srt_time(start), srt_time(end), text));
        }
        let srt = srt.trim_end_matches('\n').to_string() + "\n";
        let srt_file = parent_dir.join(format!("{base}.srt"));
        let write_srt = body.get("writeSrt").and_then(Value::as_bool).unwrap_or(true);
        if write_srt { std::fs::write(&srt_file, &srt).map_err(|e| e.to_string())?; }

        let mp3_files: Vec<PathBuf> = items
            .iter()
            .map(|i| target_dir.join(format!("{}.mp3", safe_name(&i.get("part").map(value_to_string).unwrap_or_default()))))
            .filter(|p| p.exists())
            .collect();

        let mut joined: Option<PathBuf> = None;
        let mut warning = String::new();
        if mp3_files.is_empty() {
            warning = "Chưa có file MP3 để ghép.".into();
        } else if !self.ffmpeg.exists() {
            warning = "Không tìm thấy ffmpeg.exe để ghép MP3.".into();
        } else {
            let list_file = parent_dir.join(format!(".temp-join-list-{}.txt", now_ms()));
            let list_text = mp3_files
                .iter()
                .map(|p| format!("file '{}'", p.display().to_string().replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&list_file, list_text).map_err(|e| e.to_string())?;
            let out = parent_dir.join(format!("{base}_full.mp3"));
            let result = run_hidden(&self.ffmpeg)
                .args(["-y", "-f", "concat", "-safe", "0", "-i"])
                .arg(&list_file)
                .args(["-c", "copy"])
                .arg(&out)
                .current_dir(&parent_dir)
                .output();
            let _ = std::fs::remove_file(&list_file);
            let output = result.map_err(|e| e.to_string())?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                return Err(if stderr.is_empty() { format!("ffmpeg exited with {}", output.status) } else { stderr });
            }
            joined = Some(out);
        }
        Ok(json!({
            "targetDir": target_dir,
            "parentDir": parent_dir,
            "srt": if write_srt { srt_file.file_name().map(|s| s.to_string_lossy().to_string()) } else { None },
            "srtPath": if write_srt { Some(srt_file) } else { None },
            "joinedMp3": joined.as_ref().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string()),
            "joinedMp3Path": joined,
            "warning": warning
        }))
    }

    fn probe_duration(&self, file: &Path) -> Option<f64> {
        let out = run_hidden(&self.ffmpeg).args(["-hide_banner", "-i"]).arg(file).output().ok()?;
        let text = String::from_utf8_lossy(&out.stderr);
        let c = Regex::new(r"Duration: (\d+):(\d+):(\d+(?:\.\d+)?)").unwrap().captures(&text)?;
        Some(c[1].parse::<f64>().ok()? * 3600.0 + c[2].parse::<f64>().ok()? * 60.0 + c[3].parse::<f64>().ok()?)
    }

    fn join_with_gap(&self, items: &[Value], files: &[PathBuf], gap: f64, base: &str, target_dir: &Path, parent_dir: &Path, body: &Value) -> ApiResult {
        let mut srt = String::new();
        let mut cursor = 0.0f64;
        for (index, (item, file)) in items.iter().zip(files).enumerate() {
            let dur = self.probe_duration(file).ok_or_else(|| format!("Không đọc được thời lượng {}", file.display()))?;
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            srt.push_str(&format!("{}\n{} --> {}\n{}\n\n", index + 1, srt_time(cursor), srt_time(cursor + dur), text));
            cursor += dur + gap;
        }
        let write_srt = body.get("writeSrt").and_then(Value::as_bool).unwrap_or(true);
        let srt_file = parent_dir.join(format!("{base}.srt"));
        if write_srt { std::fs::write(&srt_file, srt.trim_end_matches('\n').to_string() + "\n").map_err(|e| e.to_string())?; }
        let out = parent_dir.join(format!("{base}_full.mp3"));
        let mut cmd = run_hidden(&self.ffmpeg);
        cmd.args(["-y", "-hide_banner"]);
        for f in files { cmd.arg("-i").arg(f); }
        let n = files.len();
        let mut graph = String::new();
        for i in 0..n {
            let pad = if i + 1 < n && gap > 0.0 { format!(",apad=pad_dur={gap}") } else { String::new() };
            graph.push_str(&format!("[{i}:a]aresample=44100,aformat=sample_fmts=fltp:channel_layouts=stereo{pad}[a{i}];"));
        }
        for i in 0..n { graph.push_str(&format!("[a{i}]")); }
        graph.push_str(&format!("concat=n={n}:v=0:a=1[out]"));
        let output = cmd.args(["-filter_complex", &graph, "-map", "[out]", "-c:a", "libmp3lame", "-b:a", "192k"]).arg(&out)
            .current_dir(parent_dir).output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | "));
        }
        Ok(json!({
            "targetDir": target_dir, "parentDir": parent_dir,
            "srt": if write_srt { srt_file.file_name().map(|s| s.to_string_lossy().to_string()) } else { None },
            "srtPath": if write_srt { Some(&srt_file) } else { None },
            "joinedMp3": out.file_name().map(|s| s.to_string_lossy().to_string()), "joinedMp3Path": out, "warning": ""
        }))
    }

    // ---------- Dispatcher ----------

    pub async fn handle(&self, req: ApiRequest) -> ApiResult {
        let path = req.path.split('?').next().unwrap_or("").to_string();
        let query: HashMap<String, String> = req
            .path
            .split_once('?')
            .map(|(_, q)| {
                q.split('&')
                    .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), url_decode(v))))
                    .collect()
            })
            .unwrap_or_default();
        let body = req.body;
        let s = |k: &str| body.get(k).and_then(Value::as_str).map(String::from);

        match path.as_str() {
            // Log ghi ra file theo ngày (giống AMEEncodingLog của Media Encoder).
            "/api/log-append" => {
                let path = self.log_file_path(&s("date").unwrap_or_default())?;
                let lines: Vec<String> = body.get("lines").and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(|l| l.replace(['\r', '\n'], " ")).collect())
                    .unwrap_or_default();
                if !lines.is_empty() {
                    use std::io::Write as _;
                    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| e.to_string())?;
                    let mut text = lines.join("\r\n");
                    text.push_str("\r\n");
                    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
                }
                Ok(json!({ "path": path, "written": lines.len() }))
            }
            "/api/log-open" => {
                let path = self.log_file_path(&s("date").unwrap_or_default())?;
                if !path.exists() {
                    std::fs::write(&path, "").map_err(|e| e.to_string())?;
                }
                open_in_explorer(&path, false)?;
                Ok(json!({ "path": path }))
            }
            "/api/logs" => {
                let since: usize = query.get("since").and_then(|v| v.parse().ok()).unwrap_or(0);
                let logs = self.logs.lock().unwrap();
                let slice: Vec<&String> = logs.iter().skip(since).collect();
                Ok(json!({ "logs": slice, "total": logs.len() }))
            }
            "/api/quota" => Ok(self.quota_json()),
            "/api/status" => {
                let quota = self.quota_json();
                let s = self.session.lock().unwrap();
                Ok(json!({
                    "url": s.url, "provider": s.provider, "connected": s.initialized, "tools": s.tools,
                    "keyCount": s.keys.len(), "quota": quota,
                    "selectedTool": s.selected_tool, "hasSavedApiKey": !s.api_key.is_empty(),
                    "outputDir": self.output_dir, "dataDir": self.data_dir, "ffmpeg": self.ffmpeg
                }))
            }
            "/api/connect" => self.initialize(s("url"), s("apiKey")).await,
            "/api/save-key" => {
                let keys = parse_keys(&s("apiKey").unwrap_or_default());
                if keys.is_empty() {
                    return Err("API key trống.".into());
                }
                let count = keys.len();
                {
                    let mut sess = self.session.lock().unwrap();
                    if let Some(u) = s("url").filter(|u| !u.is_empty()) {
                        sess.url = u;
                    }
                    sess.api_key = keys[0].clone();
                    sess.keys = keys;
                }
                self.save_config()?;
                Ok(json!({ "ok": true, "hasSavedApiKey": true, "keyCount": count }))
            }
            "/api/set-provider" => {
                let want = s("provider").filter(|p| p == "aivie" || p == "sonic").ok_or("Nhà cung cấp không hợp lệ.")?;
                {
                    swap_provider(&mut self.session.lock().unwrap(), &want);
                }
                        self.save_config()?;
                Ok(json!({ "ok": true, "provider": want }))
            }
            "/api/clear-key" => {
                {
                    let mut sess = self.session.lock().unwrap();
                    sess.api_key.clear();
                    sess.keys.clear();
                }
                let _ = self.save_config();
                Ok(json!({ "ok": true, "hasSavedApiKey": false }))
            }
            "/api/read-files" => {
                let mut files = vec![];
                for raw in body.get("paths").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let full = resolve_folder_path(&normalize_folder_path(raw.as_str().unwrap_or("")));
                    let text = read_text(&full)?;
                    files.push(json!({
                        "name": full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                        "fullPath": full, "dirPath": full.parent(), "text": text
                    }));
                }
                Ok(json!({ "count": files.len(), "files": files }))
            }
            "/api/scan-folder" => {
                let folder = s("folderPath").ok_or("Chưa nhập đường dẫn thư mục.")?;
                let exts: Vec<String> = body
                    .get("extensions")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(|e| format!(".{}", e.trim_start_matches('.').to_lowercase())).collect())
                    .filter(|v: &Vec<String>| !v.is_empty())
                    .unwrap_or_else(|| vec![".txt".into()]);
                let cleaned = normalize_folder_path(&folder);
                let resolved = resolve_folder_path(&cleaned);
                let meta = std::fs::metadata(&resolved).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => format!("Không tìm thấy thư mục: {}", resolved.display()),
                    std::io::ErrorKind::PermissionDenied => format!("Không có quyền đọc thư mục: {}", resolved.display()),
                    _ => e.to_string(),
                })?;
                if !meta.is_dir() {
                    return Err("Đường dẫn không phải thư mục.".into());
                }
                let mut found = vec![];
                collect_files(&resolved, &resolved, &exts, &mut found)?;
                let root_name = resolved.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let mut files = vec![];
                for (full, rel) in found {
                    files.push(json!({
                        "name": full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                        "fullPath": full, "dirPath": full.parent(),
                        "relativePath": format!("{root_name}/{rel}"),
                        "text": read_text(&full)?
                    }));
                }
                Ok(json!({ "folderPath": resolved, "count": files.len(), "files": files }))
            }
            "/api/call-tool" => {
                if !self.session.lock().unwrap().initialized {
                    return Err("Chưa kết nối MCP. Hãy bấm Kết nối trước.".into());
                }
                let tool = s("toolName").unwrap_or_default();
                let result = self.call_tool(&tool, body.get("args").cloned().unwrap_or(json!({}))).await?;
                Ok(json!({ "result": result, "saved": Value::Null }))
            }
            "/api/start-render" => {
                if !self.session.lock().unwrap().initialized {
                    return Err("Chưa kết nối MCP. Hãy bấm Kết nối trước.".into());
                }
                self.start_render(&body).await
            }
            "/api/poll-many" => {
                let ids: Vec<String> = body.get("jobIds").and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
                self.poll_many(&ids).await
            }
            "/api/join" => {
                self.fetch_missing_clips(&body).await;
                self.join_mp3_and_srt(&body)
            }
            "/api/open-output" => {
                let mut target = self.resolve_target_directory(&s("outputFolder").unwrap_or_default());
                // Thư mục chưa có (chưa render) thì mở thư mục cha gần nhất đang tồn tại, không tạo thư mục rỗng.
                while !target.exists() {
                    match target.parent().map(Path::to_path_buf) {
                        Some(p) if p != target && !p.as_os_str().is_empty() => target = p,
                        _ => break,
                    }
                }
                open_in_explorer(&target, false)?;
                Ok(json!({ "path": target }))
            }
            "/api/open-path" => {
                // Desktop: thay cho link download, mở file bằng Explorer (chọn sẵn file).
                let raw = s("path").ok_or("Thiếu path")?;
                let p = PathBuf::from(&raw);
                let full = if p.is_absolute() {
                    p
                } else {
                    let dir = self.resolve_target_directory(&p.parent().map(|x| x.to_string_lossy().to_string()).unwrap_or_default());
                    dir.join(p.file_name().unwrap_or_default())
                };
                if !full.exists() {
                    return Err("File không tồn tại".into());
                }
                open_in_explorer(&full, true)?;
                Ok(json!({ "path": full }))
            }
            _ => Err(format!("Không có endpoint: {path}")),
        }
    }
}

#[tauri::command]
pub async fn api(backend: State<'_, Backend>, request: ApiRequest) -> Result<Value, String> {
    let path = request.path.clone();
    match backend.handle(request).await {
        Ok(body) => Ok(json!({ "status": 200, "body": body })),
        Err(message) => {
            // Lỗi "chỉ còn v2" do giao diện tự xử lý (thử v3 hoặc hiện popup), không ghi câu "Nhấn Đồng ý" gây hiểu nhầm.
            if !path.starts_with("/api/logs") && !message.contains("render bằng v2") {
                backend.log(format!("{path}: {message}"));
            }
            Ok(json!({ "status": 500, "body": { "error": message } }))
        }
    }
}

// ---------- Helpers ----------

fn run_hidden(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Mở Explorer tại thư mục, hoặc chọn sẵn một file.
/// Explorer đòi dấu ngoặc kép bao RIÊNG đường dẫn. Nếu bọc cả cụm `/select,...` (cách Rust tự làm khi
/// đường dẫn có dấu cách) thì Explorer không hiểu và mở thư mục Documents.
fn open_in_explorer(path: &Path, select: bool) -> Result<(), String> {
    let mut p = path.to_string_lossy().replace('/', "\\");
    while p.len() > 3 && p.ends_with('\\') {
        p.pop();
    }
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if select {
            cmd.raw_arg(format!("/select,\"{p}\""));
        } else {
            cmd.raw_arg(format!("\"{p}\""));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = select;
        cmd.arg(&p);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// Đọc lượt đã dùng và trạng thái khoá của từng key từ file config (để tắt mở app không bị reset).
fn load_quota(cfg: &Value) -> Quota {
    let mut quota = Quota::default();
    if let Some(obj) = cfg.get("usage").and_then(Value::as_object) {
        for (k, v) in obj {
            let ts: Vec<u64> = v.as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
            quota.used.insert(k.clone(), ts);
        }
    }
    if let Some(obj) = cfg.get("blocked").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(t) = v.as_u64() {
                quota.blocked.insert(k.clone(), t);
            }
        }
    }
    quota
}


fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Nhãn ngắn của key để hiển thị và lưu lượt dùng, không lộ cả key.
fn key_label(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let tail: String = chars[chars.len().saturating_sub(5)..].iter().collect();
    format!("…{tail}")
}

/// Tách nhiều key từ nội dung dán vào (mỗi dòng một key, hoặc lẫn trong lệnh/JSON).
pub fn parse_keys(raw: &str) -> Vec<String> {
    let re = Regex::new(r"aiv_[A-Za-z0-9_\-]{10,}").unwrap();
    let mut out: Vec<String> = vec![];
    for m in re.find_iter(raw) {
        let k = m.as_str().to_string();
        if !out.contains(&k) {
            out.push(k);
        }
    }
    if out.is_empty() {
        let single = normalize_api_key(raw);
        if !single.is_empty() {
            out.push(single);
        }
    }
    out.truncate(10);
    out
}

fn is_rate_limit(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("quá nhanh") || m.contains("rate_limited") || m.contains("rate limit") || m.contains("http 429")
}

/// Lỗi "MCP request lỗi" nghĩa là request chưa gửi được (mất mạng, timeout); lỗi khác đều do AIVIE trả về.
fn reached_aivie(msg: &str) -> bool {
    !msg.starts_with("MCP request lỗi")
}

fn parse_retry_secs(msg: &str) -> Option<u64> {
    let re = Regex::new(r"(\d+)\s*(giây|seconds?|sec|s)").unwrap();
    re.captures(msg).and_then(|c| c[1].parse().ok())
}

fn chrono_time() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let local = secs as i64 + 7 * 3600; // múi giờ Việt Nam
    format!("{:02}:{:02}:{:02}", (local / 3600) % 24, (local / 60) % 60, local % 60)
}
fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}
fn rand_suffix() -> String {
    format!("{:x}", now_ms() ^ (std::process::id() as u128))
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn normalize_api_key(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        if let Some(servers) = parsed.get("mcpServers").and_then(Value::as_object) {
            for server in servers.values() {
                let auth = server.pointer("/headers/Authorization").or(server.pointer("/headers/authorization"));
                if let Some(a) = auth.and_then(Value::as_str) {
                    return normalize_api_key(a);
                }
            }
        }
    }
    let re = Regex::new(r#"(?i)Authorization:\s*Bearer\s+([^\s"']+)"#).unwrap();
    if let Some(c) = re.captures(raw) {
        return c[1].to_string();
    }
    let re = Regex::new(r"(?i)^Bearer\s+(.+)$").unwrap();
    if let Some(c) = re.captures(raw) {
        return c[1].trim().trim_matches(|ch| ch == '"' || ch == '\'').to_string();
    }
    raw.trim_matches(|ch| ch == '"' || ch == '\'').to_string()
}

fn pick_default_tool(tools: &[Value]) -> String {
    let names = ["tts", "text_to_speech", "speech", "voice", "audio", "generate"];
    let mut best: Option<(usize, &Value)> = None;
    for tool in tools {
        let hay = format!(
            "{} {}",
            tool.get("name").and_then(Value::as_str).unwrap_or(""),
            tool.get("description").and_then(Value::as_str).unwrap_or("")
        )
        .to_lowercase();
        let score = names.iter().filter(|n| hay.contains(*n)).count();
        if best.map(|(s, _)| score > s).unwrap_or(true) {
            best = Some((score, tool));
        }
    }
    match best {
        Some((score, tool)) if score > 0 => tool.get("name").and_then(Value::as_str).unwrap_or("").into(),
        _ => tools.first().and_then(|t| t.get("name")).and_then(Value::as_str).unwrap_or("").into(),
    }
}

fn content_json(result: &Value) -> Value {
    if let Some(sc) = result.get("structuredContent") {
        return sc.clone();
    }
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    if let Ok(v) = serde_json::from_str::<Value>(text) {
                        return v;
                    }
                }
            }
        }
    }
    result.clone()
}

/// Đổi nhà cung cấp: hoán đổi url/key đang dùng với bản cất; đổi sang chính nó thì giữ nguyên.
fn swap_provider(s: &mut McpSession, want: &str) {
    if s.provider == want {
        return;
    }
    std::mem::swap(&mut s.url, &mut s.stash_url);
    std::mem::swap(&mut s.keys, &mut s.stash_keys);
    s.api_key = s.keys.first().cloned().unwrap_or_default();
    s.provider = want.into();
    s.initialized = false;
    s.tools.clear();
}

fn sonic_status(j: &Value) -> &'static str {
    match j.get("status").and_then(Value::as_str).unwrap_or("") {
        "admitted" => "queued",
        "running" => "rendering",
        "succeeded" => "completed",
        "partial" => "completed", // có đoạn xong, có đoạn lỗi: tải đoạn xong, đoạn lỗi báo riêng
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => "queued",
    }
}

fn job_status(data: &Value) -> String {
    data.get("status")
        .or(data.pointer("/job/status"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

fn find_job_id(result: &Value) -> Option<String> {
    let data = content_json(result);
    ["/job_id", "/id", "/job/id", "/job/job_id"]
        .iter()
        .find_map(|p| data.pointer(p).map(value_to_string).filter(|s| !s.is_empty()))
}

fn safe_name(name: &str) -> String {
    let name = if name.is_empty() { "clip" } else { name };
    name.chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20 { '_' } else { c })
        .take(80)
        .collect()
}

fn safe_relative_path(cleaned: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for part in cleaned.split(|c| c == '\\' || c == '/') {
        if part.is_empty() {
            continue;
        }
        let mut p = safe_name(part);
        if p.chars().all(|c| c == '.') {
            p = "_".into();
        }
        out.push(p);
    }
    out
}

fn normalize_folder_path(input: &str) -> String {
    input.trim().trim_matches(|c| c == '"' || c == '\'').replace(['\r', '\n'], "").trim().to_string()
}

fn is_disk_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || s.starts_with("\\\\")
}

fn resolve_folder_path(input: &str) -> PathBuf {
    let cleaned = normalize_folder_path(input);
    PathBuf::from(cleaned)
}

fn read_text(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}').to_string())
}

fn collect_files(root: &Path, current: &Path, exts: &[String], found: &mut Vec<(PathBuf, String)>) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(current).map_err(|e| e.to_string())?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, exts, found)?;
        } else if path.is_file() {
            let lower = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            if exts.iter().any(|e| lower.ends_with(e)) {
                let rel = path.strip_prefix(root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
                found.push((path, rel));
            }
        }
    }
    Ok(())
}

fn downloaded_job(jobs: &HashMap<String, RenderJob>, path: &Path) -> Option<String> {
    jobs.iter().find(|(_, j)| j.downloaded && j.full_path == path).map(|(id, _)| id.clone())
}

/// Số của các clip bị thiếu, chỉ khi đã có ít nhất một clip khác.
fn missing_clips(files: &[PathBuf]) -> Vec<String> {
    if !files.iter().any(|p| p.exists()) {
        return vec![];
    }
    files.iter().filter(|p| !p.exists()).filter_map(|p| p.file_stem()).map(|s| s.to_string_lossy().to_string()).collect()
}

fn srt_time(total_seconds: f64) -> String {
    let total_ms = (total_seconds * 1000.0).round().max(0.0) as u64;
    let ms = total_ms % 1000;
    let total = total_ms / 1000;
    format!("{:02}:{:02}:{:02},{:03}", total / 3600, (total / 60) % 60, total % 60, ms)
}

fn parse_srt_time(value: &str) -> Option<f64> {
    let re = Regex::new(r"^(\d{2}):(\d{2}):(\d{2})[,.](\d{3})$").unwrap();
    let c = re.captures(value.trim())?;
    let n = |i: usize| c[i].parse::<f64>().unwrap_or(0.0);
    Some(n(1) * 3600.0 + n(2) * 60.0 + n(3) + n(4) / 1000.0)
}

fn estimate_duration(text: &str) -> f64 {
    ((text.chars().count() as f64) / 18.0).ceil().max(2.0)
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_survives_restart() {
        let key = "aiv_abcdefghijklmnopqrstuvwxyz_wP0XA";
        let label = key_label(key);
        let mut q = Quota::default();
        q.used.insert(label.clone(), vec![100, 200, 300]);
        q.blocked.insert(label.clone(), 999);
        // Ghi ra đúng như save_config, rồi đọc lại như lúc mở app.
        let saved = serde_json::to_string_pretty(&json!({ "usage": json!(q.used), "blocked": json!(q.blocked) })).unwrap();
        let loaded = load_quota(&serde_json::from_str(&saved).unwrap());
        assert_eq!(loaded.used.get(&label).map(|v| v.len()), Some(3));
        assert_eq!(loaded.blocked.get(&label), Some(&999));
    }

    #[test]
    fn switches_key_at_59() {
        assert_eq!(JOBS_USABLE, 59);
        assert!(JOBS_USABLE < JOBS_PER_HOUR);
    }

    #[test]
    fn refused_create_still_counts() {
        // AIVIE từ chối (bảo trì v3/v4, lỗi HTTP) vẫn tính lượt; chỉ lỗi mạng mới trả lượt.
        assert!(reached_aivie("V3 và V4 đang được nguồn ElevenLabs bảo trì, nên giọng sẽ được render bằng v2. Nhấn Đồng ý để tiếp tục."));
        assert!(reached_aivie("MCP HTTP 409: job.model_v2_only"));
        assert!(!reached_aivie("MCP request lỗi: error sending request for url"));
    }

    #[test]
    fn join_refuses_a_missing_clip() {
        let dir = std::env::temp_dir().join(format!("nv-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<PathBuf> = (1..=3).map(|i| dir.join(format!("{i}.mp3"))).collect();
        assert!(missing_clips(&files).is_empty()); // chưa render clip nào: chỉ tạo SRT
        std::fs::write(&files[0], "a").unwrap();
        std::fs::write(&files[2], "c").unwrap();
        assert_eq!(missing_clips(&files), vec!["2"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn maps_sonic_job_status() {
        let st = |s: &str| sonic_status(&json!({ "status": s }));
        assert_eq!(
            [st("admitted"), st("running"), st("succeeded"), st("failed"), st("partial"), st("cancelled")],
            ["queued", "rendering", "completed", "failed", "completed", "cancelled"]
        );
    }

    #[test]
    fn switching_provider_swaps_keys_and_keeps_both() {
        let mut s = McpSession {
            provider: "aivie".into(), stash_url: "sonic-url".into(), stash_keys: vec!["wp_1".into()],
            url: "aivie-url".into(), api_key: "aiv_1".into(), keys: vec!["aiv_1".into(), "aiv_2".into()],
            protocol_version: String::new(), tools: vec![json!({})], selected_tool: String::new(), initialized: true,
        };
        swap_provider(&mut s, "sonic");
        assert_eq!((s.provider.as_str(), s.url.as_str(), s.api_key.as_str()), ("sonic", "sonic-url", "wp_1"));
        assert_eq!(s.stash_keys, vec!["aiv_1", "aiv_2"]);
        assert!(!s.initialized && s.tools.is_empty());
        swap_provider(&mut s, "sonic"); // đổi sang chính nó: không làm gì
        assert_eq!(s.api_key, "wp_1");
        swap_provider(&mut s, "aivie");
        assert_eq!((s.url.as_str(), s.keys.len()), ("aivie-url", 2));
    }

    #[test]
    fn finds_the_finished_job_of_a_lost_clip() {
        let job = |path: &str, downloaded| RenderJob { filename: String::new(), full_path: PathBuf::from(path), downloaded, clips: vec![] };
        let jobs = HashMap::from([("failed".to_string(), job("a/5.mp3", false)), ("done".to_string(), job("a/5.mp3", true))]);
        assert_eq!(downloaded_job(&jobs, Path::new("a/5.mp3")).as_deref(), Some("done"));
        assert_eq!(downloaded_job(&jobs, Path::new("a/6.mp3")), None);
    }

    #[test]
    fn parses_many_keys() {
        let keys = parse_keys("aiv_aaaaaaaaaaaaaaaa\n aiv_bbbbbbbbbbbbbbbb \naiv_aaaaaaaaaaaaaaaa");
        assert_eq!(keys.len(), 2);
    }
}
