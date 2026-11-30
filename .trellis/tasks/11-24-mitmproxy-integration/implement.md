# Implement plan: 外部 mitmproxy 产品化（内置官方二进制 v2）

> v2 需求变更：D1 从"检测本机安装并引导"改为"打包官方预编译二进制随应用分发"。
> 前一版已实现"检测 PATH + 引导安装"，本清单只列出**需要改动/新增**的部分；
> 未列出的进程托管、互斥、数据回流、面板交互等逻辑保持现状。

## Ordered checklist

### 1. 资源准备脚本（新增，打包链路的地基）

- [ ] 1.1 新增 `scripts/prepare-mitmproxy.sh`（macOS/Linux）与 `scripts/prepare-mitmproxy.ps1`（Windows）。
  - 固定版本常量 `MITM_VERSION=12.3.1`，下载基址 `https://downloads.mitmproxy.org/<ver>/`。
  - 平台→文件名映射：`macos-arm64.tar.gz` / `macos-x86_64.tar.gz` / `linux-x86_64.tar.gz` / `linux-aarch64.tar.gz` / `windows-x86_64.zip`。
  - 下载到临时文件 → 校验 HTTP 200 与文件非空 → 解压到 `src-tauri/resources/mitmproxy/`。
  - 幂等：目标已存在且版本文件匹配则跳过；支持 `--force` 与 `--version <v>`。
  - 下载失败要 fail-fast 并给出明确报错，不产出残缺资源目录。
  - macOS 解压后是 `mitmproxy.app/`：改名为 `runtime/`，删掉 `Info.plist` 与 `_CodeSignature`，在 `Contents/MacOS/` 下建 `_internal → ../Frameworks` 软链（PyInstaller 定位运行时必需）。整体保留，不抽单文件（v2.1：去掉 `.app` 外壳，避免被当独立应用做 Gatekeeper 校验）。
  - Windows/Linux 解压后是目录形态，同样整体保留。
  - 写一个 `VERSION` 文件记录版本，供 Rust 端读取与幂等判断。
- [ ] 1.2 `.gitignore` 加入 `src-tauri/resources/mitmproxy/`（二进制不入库，CI 与本地按需生成）。

### 2. Tauri 资源配置

- [ ] 2.1 `src-tauri/tauri.conf.json` 的 `bundle` 加 `"resources": ["resources/mitmproxy"]`。
- [ ] 2.2 确认 `AppHandle::path().resolve("resources/mitmproxy/...", BaseDirectory::Resource)` 在开发态与打包态都能定位：
  - 打包态：资源在 `resource_dir()` 下。
  - 开发态（未执行准备脚本）：resolve 失败 → `MitmStatus.available=false` + `install_hint` 指向 `scripts/prepare-mitmproxy.*`。

### 3. Rust `mitm.rs` 定位逻辑改造

- [ ] 3.1 `detect()` / `find_executable()` 从"PATH 上 `which mitmdump`"改为：接收 `AppHandle`，用 `path().resolve()` 拼出内置 mitmdump 路径并检查存在/可执行。
  - macOS：`resources/mitmproxy/runtime/Contents/MacOS/mitmdump`（`_internal` 软链已由准备脚本建好）
  - Windows：`resources/mitmproxy/<解压目录>/mitmdump.exe`（以实际解压目录为准）
  - Linux：`resources/mitmproxy/<解压目录>/mitmdump`
  - 用 `#[cfg(target_os)]` 分支；路径解析集中在一个函数，便于单测纯逻辑部分。
- [ ] 3.2 启动参数追加 `--set confdir=<app_data_dir>/mitmproxy`，CA 与配置落在应用私有目录，不写用户 HOME。
  - `MitmStatus.ca_path` 同步指向该目录；`export_mitm_ca` 从该目录读。
- [ ] 3.3 `install_hint` 文案从"pip install mitmproxy / brew install"改为"运行 `scripts/prepare-mitmproxy.sh --force`（开发态）"或"安装包不完整，请重装（分发态）"。
- [ ] 3.4 单测：平台→资源相对路径映射、confdir 路径拼装、版本文件解析、缺失时的 hint 非空。

### 4. 命令签名调整（因需要 AppHandle）

- [ ] 4.1 `mitm_status(app: AppHandle)`、`start_mitm_capture(app: AppHandle, ...)` 增加 AppHandle 参数以定位资源；`lib.rs` 注册不变（命令名不变，`ipc.ts` 调用签名不变）。
- [ ] 4.2 若 `export_mitm_ca` 也需从 confdir 读，同样加 AppHandle。

### 5. 打包脚本与 CI

- [ ] 5.1 `scripts/package.sh`：在 `npm install` 之后、tauri 构建之前调用 `prepare-mitmproxy.sh`，失败即中止打包；BUILD-INFO.md 记录内置 mitmproxy 版本。
- [ ] 5.2 `scripts/package.ps1`：同样接入 `prepare-mitmproxy.ps1`。
- [ ] 5.3 `.github/workflows/release.yml`：无需额外下载步骤（package 脚本已负责），但确认 Windows runner 有 Expand-Archive、Linux/macOS 有 tar；资源下载走 HTTPS 直链，不依赖 GitHub Release API。
- [ ] 5.4 `setup.sh` / `setup.ps1`：`--build` 模式已走 package 脚本自动准备；`--dev` 模式可选加一个 `--prepare-mitm` 开关（非必须，先保持手动执行准备脚本）。

### 6. 文档

- [ ] 6.1 README 抓包章节：更新外部 MITM 一节——"mitmproxy 已随应用内置，无需手动安装"，并说明开发态如何执行准备脚本、内置版本如何升级。
- [ ] 6.2 旧"检测本机安装 / 手动 pip install" 的文案全部替换。

### 7. 验证

- [ ] 7.1 `cd src-tauri && cargo test --lib`（含新增单测）。
- [ ] 7.2 `npm run build`。
- [ ] 7.3 本地跑一次 `bash scripts/prepare-mitmproxy.sh --force`，确认 `src-tauri/resources/mitmproxy/` 产出且 `VERSION` 正确；macOS 上确认产物是 `runtime/`（无 `.app`）、`Contents/MacOS/_internal` 软链有效、直接执行 `<runtime>/Contents/MacOS/mitmdump --version` 成功。
- [ ] 7.4 真机验收 AC1b / AC3 / AC4（需已授权 Android 设备 + 满足证书信任条件）；AC1（资源缺失）用临时重命名资源目录模拟。

## Validation commands

```bash
cd src-tauri && cargo test --lib
npm run build
bash scripts/prepare-mitmproxy.sh --force && cat src-tauri/resources/mitmproxy/VERSION
```

## Risky files / rollback points

- `src-tauri/tauri.conf.json` — 加 `bundle.resources`；改动小但影响所有平台打包，务必三平台各跑一次。
- `scripts/package.sh` / `package.ps1` / `release.yml` — 打包链路；新增下载步骤要 fail-fast，避免产出一个"看着正常但没有内置 mitmproxy"的安装包。
- `src-tauri/src/mitm.rs` 的 `detect()` — 从 PATH 切到资源定位；命令签名变化要同步 `commands.rs` 与前端（命令名不变则前端无感）。
- 资源目录不入库（`.gitignore`），CI 每次构建都要下载 ~53–103MB；注意缓存与超时设置。

## Follow-up checks before resume

- [ ] PRD 的 D1 v2 与 design.md 的"resources 整体打包"一致。
- [ ] 官方包 URL 与版本常量已实测可达（12.3.1 四平台）。
- [ ] 前一版已有的进程托管/互斥/回流/面板代码保持不动，只改"从哪找 mitmdump"与"confdir 落哪"。
