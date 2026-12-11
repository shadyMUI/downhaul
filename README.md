# Downhaul

Downloader per Windows e Android. Qualità reale fino al 4K, solo audio fino a
320 kbps, pausa e ripresa. Basato su [yt-dlp](https://github.com/yt-dlp/yt-dlp).

- **Windows 10 e 11 (x64)**: [Downhaul-windows-x64-setup.exe](https://github.com/shadyMUI/downhaul/releases/latest/download/Downhaul-windows-x64-setup.exe) — scarica e apri l'installer. yt-dlp e ffmpeg sono già dentro.
- **Android 7 o successivo (arm64)**: [Downhaul-android-arm64.apk](https://github.com/shadyMUI/downhaul/releases/latest/download/Downhaul-android-arm64.apk) — apri l'APK e consenti l'installazione da questa fonte.

Sito: <https://shadymui.github.io/downhaul/>

## Cosa fa

- Sceglie la qualità massima vera del video, oppure una risoluzione, un codec e un bitrate a mano.
- Scarica solo l'audio in MP3, M4A, Opus o WAV.
- Mostra l'avanzamento anche sui flussi HLS.
- Pausa, riprende, annulla e cancella il file. La coda resta dopo un riavvio.
- Su Android accetta i link condivisi dalle altre app e mostra una notifica.

## Cosa non fa

- Non scarica contenuti protetti da DRM (Netflix, Prime Video, Spotify e simili).
- Quando un sito chiede il login, legge i cookie del browser (Brave, Firefox, Chrome o Edge). Apri il sito nel browser e accedi prima di scaricare.

## Struttura

- `crates/downhaul-core`: motore di download, router, coda e bridge a yt-dlp.
- `crates/downhaul`: programma da terminale.
- `src-tauri`: app desktop Tauri e progetto Android. `src-tauri/src/video.rs` è il percorso Android, `src-tauri/src/media.rs` quello desktop.
- `ui`: interfaccia condivisa da desktop e telefono, senza framework.
- `docs`: sito pubblicato con GitHub Pages.

## Compilare

Serve Rust, Node.js e, per Android, Android SDK e NDK.

```sh
# desktop
cmd //c "scripts\cargo-msvc.cmd build --release --manifest-path src-tauri\Cargo.toml"

# installer Windows (yt-dlp.exe e ffmpeg.exe vanno in src-tauri\resources)
cmd //c "scripts\build-windows-installer.cmd"

# test del motore e dell'app
cmd //c "scripts\cargo-msvc.cmd test --lib --manifest-path src-tauri\Cargo.toml"

# telefono (arm64)
npm run android
```

## Licenza

MIT. yt-dlp, FFmpeg, QuickJS e youtubedl-android hanno le loro licenze.
Scarica solo contenuti che hai il diritto di scaricare.
