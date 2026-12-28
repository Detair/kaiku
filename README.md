<div align="center">
  <img src="kaiku-landing/assets/images/extracted/floki_logo_circle.png" alt="Kaiku Logo" width="250" />
  <h1 style="color: #88C0D0;">Kaiku</h1>
  <p><b style="color: #B48EAD;">The Echo of Victory — Next-Gen Voice Chat for Gamers</b></p>
  <p>
    <a href="https://github.com/detair/kaiku/releases"><img alt="Platform" src="https://img.shields.io/badge/platform-linux-2E3440.svg?style=flat-square&logo=linux&logoColor=88C0D0" /></a>
    <a href="https://github.com/detair/kaiku/issues"><img alt="Issues" src="https://img.shields.io/github/issues/detair/kaiku?style=flat-square&color=88C0D0&labelColor=2E3440" /></a>
    <a href="https://github.com/detair/kaiku/blob/main/LICENSE"><img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-B48EAD.svg?style=flat-square&labelColor=2E3440" /></a>
  </p>
</div>

---

> [!WARNING]
> **Early version for people who like to tinker.** You can download the apps and run your own server today, but expect rough edges and changes between release candidates. Keep backups.

## <span style="color: #88C0D0;">🐺 What is Kaiku?</span>

**Kaiku** (Finnish for *Echo*) is a modern, high-performance voice chat and Server-Centric overlay built specifically for gamers and esports teams who demand low-latency, reliable communication without system bloat. 

Echoing the quiet precision of the North, Kaiku ensures your pack stays connected, pulling inspiration from the sleek aesthetics of CachyOS Nordic combined with a robust WebRTC and Tauri-powered architecture.

## <span style="color: #88C0D0;">✨ Key Capabilities</span>

- ⚡ <b style="color: #B48EAD;">Low Latency Audio</b>: Optimized routing for immediate delivery of your callouts.
- 🛡️ <b style="color: #B48EAD;">Absolute Data Freedom</b>: Stop paying with your data. Self-hosted, so your team's strategy and conversations stay on a server you control.
- 💻 <b style="color: #B48EAD;">Minimal Resource Footprint</b>: Uses minimal CPU. Play your games without FPS drops or frame pacing issues.

## <span style="color: #88C0D0;">🖥️ Deploying Your Pack (Self-Hosting)</span>

Kaiku is designed from the ground up for **self-hosting**, giving you absolute sovereignty over your community's data and communication infrastructure. Unlike corporate alternatives that harvest your conversations, Kaiku ensures true freedom. Whether you are running a casual guild server or a massive esports organization, Kaiku scales with you.

You need a Linux machine with Docker, a domain name that leads to it and a few open ports; a computer at home works too:

```bash
git clone https://github.com/Detair/kaiku.git && cd kaiku
git checkout v<version>   # a release from the releases page
infra/scripts/setup.sh --domain chat.example.com --email you@example.com
```

👉 **[Your own server, step by step](docs/admin-guide/ops/own-server.md)**, also for a server at home behind a router. Everything else is in the [Admin Guide](docs/admin-guide/self-hosting.md).

## <span style="color: #88C0D0;">⬇️ Download the Apps</span>

All downloads are on the **[releases page](https://github.com/Detair/kaiku/releases)**, under *Assets* of the newest version:

| System | File |
|--------|------|
| Windows | `…-setup.exe` |
| macOS | `….dmg` |
| Linux | `….AppImage` or `….deb` |
| Android | `….apk` |
| Browser | nothing to download: open the address of your server |

At the first start the app asks for the address of your Kaiku server.

- **Good to know for now:** **calls** in direct messages need the desktop or Android app; the browser has voice **channels** only. The desktop app has no echo cancellation yet, so use a headset or push-to-talk. Release candidates do not update themselves: install the newer version over the old one.

## <span style="color: #88C0D0;">🏗️ Architecture</span>

Built for maximum performance and minimum bloat:
- **Frontend**: Solid.js for extreme reactivity and a premium glassmorphic UI.
- **Backend/Desktop Integration**: Tauri (Rust) for native OS-level performance with a tiny memory footprint.
- **Audio Engine**: Fine-tuned WebRTC for flawless real-time communication.

👉 **[Explore the Architecture Overview](docs/developer-guide/architecture/architecture.md)**

## <span style="color: #88C0D0;">🔒 Security & Privacy</span>

We don't want your data: you host Kaiku yourself, and everything between the apps and your server is encrypted (TLS 1.3, DTLS-SRTP for voice and video). Whoever runs the server can read the messages stored on it. End-to-end encryption, which would rule that out, is planned after v1.0.

👉 **[Review our Security & Encryption Protocols](docs/developer-guide/security/security.md)**

## <span style="color: #88C0D0;">🚀 Quick Start (Development)</span>

1. Clone the repository: `git clone https://github.com/detair/kaiku.git`
2. Set up the tools, `.env` and the database: `make setup`
3. Start the server: `make server`
4. Start the desktop app in a second terminal: `make client`

Details: [Development Setup Guide](docs/developer-guide/development/setup.md)

## <span style="color: #88C0D0;">🤝 Contributing & License</span>

We welcome contributions! Please read our `CONTRIBUTING.md` (coming soon). Kaiku is released under the **MIT License** or the **Apache License 2.0**, at your option.

---
<div align="center">
  <p><i style="color: #D8DEE9;">"Don't let your voice get lost in the noise. Join the Pack."</i></p>
  <p><small><b>Disclaimer:</b> This project, including its code and documentation, was created with the assistance of Artificial Intelligence.</small></p>
</div>
