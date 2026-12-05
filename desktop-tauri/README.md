# NaturalVoice Desktop (Tauri)

Bản desktop đóng gói từ web app trong `../app`. Người dùng cuối chỉ cần chạy installer,
mở app, dán API key AIVIE và bấm Kết nối. Không cần cài Node hay ffmpeg.

## Cấu trúc

- Giao diện: React trong `../app`, Tauri tự build ra `../app/dist`.
- Backend: Rust trong `src-tauri/src/backend.rs` (giao diện gọi qua `invoke("api")`).
- ffmpeg: `src-tauri/resources/ffmpeg.exe` được đóng kèm.
- Config (API key): `%APPDATA%\vn.kavomedia.naturalvoice\local-config.json`
- Output mặc định: `Documents\NaturalVoice`

## Build

Yêu cầu: Node 22+, Rust stable, NSIS (Tauri tự tải).

```powershell
cd D:\NaturalVoice\desktop-tauri
npm install
npm run build
```

Installer: `src-tauri\target\release\bundle\nsis\NaturalVoice_1.0.0_x64-setup.exe`

Chạy thử không cài: `npm run dev`.


