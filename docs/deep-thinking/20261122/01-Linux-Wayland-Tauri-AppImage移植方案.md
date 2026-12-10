# Linux Wayland Tauri AppImage 移植方案

> 日期：2026-11-22  
> 状态：首版实现完成，待真实 GUI 验收  
> 任务类型：跨平台移植  
> 目标系统：Zorin OS 18.1 / GNOME 46 / Wayland / x86_64  
> 选定方案：统一 Tauri 桌面端 + 用户级 AppImage

## 方案逻辑通俗说明

当前项目有完整的 macOS 客户端，也有一套已经实现米家云、Home Assistant、设备合成、自然语言指令、撤销、定时和习惯推荐的 Tauri/TypeScript 客户端。Linux 版不另起一套业务逻辑，而是在现有 Tauri 客户端上补齐 Linux 的桌面适配层。

Linux 程序启动后通过用户会话中的托盘菜单显示和隐藏控制面板，面板里的米家云扫码、Home Assistant 连接和设备控制沿用现有实现。密码、米家会话和 HA Token 使用 Linux Secret Service（由本机的 libsecret/钥匙串服务提供），不会写进网页缓存或普通配置文件。安装包采用 AppImage，用户把它放到自己的目录即可运行；更新时下载、校验并替换用户自己拥有的文件，不触碰系统目录，也不请求 sudo。

Wayland 不允许普通应用像 macOS 或 Windows 那样自由读取全局键盘并精确把窗口锚定在托盘图标旁。因此 Linux 版把托盘菜单作为主入口，取消全局快捷键依赖；窗口定位只做尽力而为的增强，验收重点是打开托盘菜单后能稳定显示/隐藏面板。macOS 专属的 Apple Shortcuts、App Intents 和系统事件接口不直接照搬；能通过 Linux 桌面能力实现的入口提供等价操作，确实没有等价接口的能力在界面中标明暂不支持。

## 影响点说明

- **功能**：新增 Linux 桌面启动、托盘控制、米家云扫码、Home Assistant 连接、设备控制、设置和用户级更新。
- **模块**：复用 `windows/src` 的 TypeScript UI/核心逻辑；扩展 `windows/src-tauri/src/main.rs` 的 Linux 分支；调整凭据、授权来源、浏览器打开、更新和窗口定位。
- **文件**：预计涉及 `windows/src-tauri/Cargo.toml`、`Cargo.lock`、`src/main.rs`、`tauri.conf.json`、`capabilities/default.json`、`windows/src/core/secureStore.ts`、`windows/src/core/updateChecker.ts`、`windows/src/ui/app.ts`，并新增 Linux 打包、安装、桌面文件和测试文件。
- **数据**：米家会话、HA Token、AI Key 迁移到 Linux Secret Service；普通偏好和授权来源放入 XDG 用户目录；不改变现有设备数据模型和共享 golden 语料。
- **配置**：Tauri 目标增加 Linux AppImage；移除 Linux 全局快捷键设置入口；更新器识别 Linux AppImage；桌面文件使用用户级路径。
- **上下游接口**：米家云和 Home Assistant 协议保持不变；GitHub 发布附件增加 Linux AppImage、SHA-256 和 Ed25519 签名文件。

## 一、需求澄清记录

1. 目标系统：本机 Zorin OS 18.1，GNOME 46，Wayland。
2. 功能基线：以 macOS 版为基线，优先达到真实米家和 Home Assistant 控制。
3. 权限约束：安装、运行、更新均只使用普通用户权限；不依赖 sudo、polkit 或系统级服务。
4. 快捷键约束：不要求 Wayland 全局快捷键，使用托盘点击和应用内快捷键。
5. 平台差异：Linux 尽量提供 macOS 系统集成的等价入口；没有等价接口的能力明确标注不支持。
6. 第一阶段验收：普通用户可安装、启动、通过托盘控制，并连接米家/HA。

## 二、基本事实与硬约束

- `windows/src` 已包含可复用的 TypeScript 设备模型、米家云、Home Assistant、意图解析、撤销、定时和习惯推荐。
- 当前 Rust 桌面入口仍绑定 Windows Credential Manager、`APPDATA`、`.exe/.msi` 更新和 Windows 浏览器启动。
- 本机已安装 GTK/WebKitGTK、libsecret、libayatana-appindicator，并提供 GNOME/Zorin AppIndicator 扩展。
- Wayland 下普通应用不能可靠取得全局键盘，也不能保证把任意窗口设置到托盘图标旁的精确坐标。
- 凭据不得回退到 `localStorage` 或普通配置文件；既有 ADR-0004、ADR-0005 和 `CODING_STANDARDS.md` 的安全约束继续有效。
- Linux 核心协议逻辑继续遵循 ADR-0003 和 ADR-0006：业务规则保持可测试，跨端行为由共享 golden 语料约束。

## 三、现状与影响分析

### 3.1 现有可复用资产

- `windows/src/core/miCloudClient.ts`：米家云登录、区域、会话和 MIoT 数据。
- `windows/src/core/homeAssistant.ts`：Home Assistant WebSocket 快照和指令。
- `windows/src/core/assistant.ts`：本地意图解析与 AI 回退。
- `windows/src/core/secureStore.ts`：凭据边界和无明文迁移逻辑，需要替换后端实现。
- `windows/src/core/updateChecker.ts`：GitHub 发布检查和签名资产选择，需要增加 Linux AppImage。
- `windows/src/ui/app.ts` 与 `styles.css`：控制面板、设置、布局、GrokBall 和托盘交互。

### 3.2 当前 Linux 阻断点

- `keyring` 依赖只在 Windows 条件下声明，Linux 没有 Secret Service 后端。
- 授权来源持久化只读取 `APPDATA`；Linux 运行时会没有路径。
- Linux `open_url_in_browser` 为空实现。
- 更新器只接受 `.exe` 和 `.msi`，安装流程会尝试 Windows 提权语义。
- 默认注册全局快捷键；Wayland 下不应把注册成功作为启动条件。
- Windows 风格托盘锚点计算不适用于 Wayland。
- Linux 的实际托盘可见性取决于 AppIndicator 扩展，需要真机 GUI 验证。

## 四、选定方案：统一 Tauri + 用户级 AppImage

### 4.1 实现思路

1. 保持现有 TypeScript UI 和业务核心不变，抽出 Tauri 平台边界。
2. 在 Rust 中按 `target_os = "linux"` 增加：
   - Secret Service 凭据后端；
   - XDG 配置目录、数据目录和缓存目录；
   - `xdg-open` 浏览器启动；
   - 用户级授权来源文件；
   - AppImage 更新下载、校验、暂存和用户路径替换。
3. Linux 启动时不注册全局快捷键，使用 AppIndicator 托盘菜单中的“打开/隐藏控制中心”显示/隐藏面板。
4. Linux 窗口采用系统允许的稳定位置策略，不能把精确托盘锚定写成硬保证。
5. Tauri 打包增加 Linux AppImage；安装脚本只写用户目录和用户级 `.desktop` 文件。
6. 发布流程增加 Linux AppImage、`.sha256` 和 `.ed25519.sig`，复用 ADR-0005 的签名公钥和 fail-closed 校验。
7. 将 Linux 平台行为加入测试矩阵，协议、意图、MIoT 合成继续使用共享 golden 语料。

### 4.2 预计改动文件

- 修改：`windows/src-tauri/Cargo.toml`、`windows/src-tauri/Cargo.lock`、`windows/src-tauri/src/main.rs`、`windows/src-tauri/tauri.conf.json`、`windows/src-tauri/capabilities/default.json`。
- 修改：`windows/src/core/secureStore.ts`、`windows/src/core/updateChecker.ts`、`windows/src/ui/app.ts` 及必要的国际化文案。
- 新增：Linux 用户级安装/更新脚本、`.desktop` 文件模板、Linux 打包配置、Rust/TypeScript 平台适配测试。
- 可能调整：CI 发布工作流和 README 的平台矩阵、安装说明、已知限制。

### 4.3 运维考量

- **资源生命周期**：更新包先写用户临时目录，校验成功后才替换；失败和退出时清理暂存文件。
- **数据保护**：凭据进入 Secret Service；授权来源和普通偏好按 XDG 目录保存；不写系统目录。
- **可观测性**：启动时记录平台、托盘后端、Secret Service 可用性和更新阶段；错误展示在设置页，不静默切换明文存储。
- **可重跑幂等**：安装脚本重复执行只覆盖用户自己的同名文件；更新使用临时文件和原子替换，重复下载不会破坏当前版本。
- **容量预估**：单个 AppImage 和签名附件按发布包大小增长；用户缓存沿用现有清理策略，不新增无限增长的数据目录。

### 4.4 优点、缺点与风险

**优点**

- 业务逻辑和 UI 复用率最高，跨端漂移最小。
- AppImage、XDG 用户目录和 Secret Service 都能满足普通用户权限要求。
- 第一阶段可直接验证米家云和 Home Assistant 真实连接。

**缺点与风险**

- GNOME/Zorin 的托盘依赖 AppIndicator 兼容扩展；当前锁定的 Tauri AppIndicator 后端以托盘菜单提供“打开/隐藏控制中心”，没有扩展时仍可通过用户级 `.desktop` 启动入口打开面板，但托盘验收会失败。
- Wayland 不保证精确托盘锚点，也不提供普通应用可依赖的全局热键注册；Linux 首版默认不注册全局热键，使用托盘点击和面板内快捷键。
- WebKitGTK 的语音识别能力与 macOS 不同，语音功能可能需要降级说明。
- AppImage 自更新只能替换用户可写路径；系统目录安装的副本只能提示用户手动更新。

## 五、候选方案对比

| 方案 | 复用现有功能 | 普通用户安装更新 | Wayland 适配 | 实施风险 | 长期维护 |
| --- | --- | --- | --- | --- | --- |
| 统一 Tauri + 用户级 AppImage | 高 | 高 | 中高 | 中 | 高 |
| Flatpak 用户沙盒 | 高 | 高 | 高 | 中高 | 高 |
| 原生 GTK/Swift 重写 | 低 | 中 | 高 | 很高 | 低 |

Flatpak 的沙盒权限、局域网访问、摄像机桥接和托盘集成需要额外声明，适合后续分发渠道建设；本阶段优先选择 AppImage 以缩短真实设备验证路径。

## 六、对抗性审查结论

1. **托盘不可见**：启动时检测托盘构建结果；设置页提供“显示控制面板”兜底，并保留用户级 `.desktop` 启动入口。
2. **Wayland 定位失败**：只验收可靠显示/隐藏，不验收精确锚定；窗口定位算法失败时回退到屏幕可见区域。
3. **Secret Service 未运行**：明确显示凭据服务不可用并停止保存；绝不回写明文。
4. **AppImage 无写权限**：下载和签名校验仍可完成，但替换前检查路径可写；不可写时保留当前版本并提示用户移动到用户目录。
5. **平台行为漂移**：新增 Linux 适配不复制协议规则；共享 golden 测试仍是合并门槛。
6. **真实设备覆盖不足**：第一阶段同时验收米家云扫码和 HA Token 连接，至少保留一个可重复的 Demo/Mock 回归路径。
7. **更新包供应链风险**：Linux 包沿用 SHA-256 + Ed25519 双校验，缺签名或不匹配时拒绝安装。

## 七、实施顺序与回滚路径

### 实施顺序

1. 建立 Linux target 编译与 Tauri 最小启动路径。
2. 接入 Linux Secret Service、XDG 路径和浏览器打开。
3. 关闭 Linux 全局快捷键依赖，完成托盘显示/隐藏与 Wayland 窗口回退定位。
4. 增加 Linux AppImage 打包和用户级安装脚本。
5. 增加 Linux AppImage 更新、SHA-256/Ed25519 校验和用户路径替换。
6. 在本机普通用户下验证米家云扫码、Home Assistant 连接、托盘操作和重启后凭据保留。
7. 更新 README、平台矩阵、CI 和发布资产说明。

### 回滚路径

- Linux 代码通过 `target_os = "linux"` 隔离；Windows/macOS 构建可独立回退。
- AppImage 更新只替换用户路径中的文件，保留上一版本临时备份或失败时继续运行旧版本。
- Secret Service 迁移只新增 Linux 存储位置，不删除现有 Windows/macOS 凭据。
- 若托盘或更新适配失败，可先保留“从用户级桌面入口启动面板”的 Linux 构建，不影响其他平台。

## 八、待验证事项

- Zorin AppIndicator 扩展在当前用户会话中是否实际启用，托盘图标是否可见。
- 本机 Secret Service 是否已解锁并能完成读写。
- WebKitGTK 下语音识别是否可用，若不可用需要展示明确降级文案。
- AppImage 用户目录替换和 `.desktop` 文件在本机 GNOME 菜单中的行为。
- `cargo check --locked` 已在当前 Linux 主机通过；真实 GUI、Secret Service 和设备连接仍需按验收步骤执行。

## 决策记录

- **选定方案**：统一 Tauri + 用户级 AppImage。
- **确认时间**：2026-11-22（Asia/Shanghai）。
- **用户备注**：用户确认目标为本机 Wayland 桌面；Linux 版以 macOS 功能为基线；第一阶段必须在普通用户权限下安装、启动、托盘控制并连接米家/HA；不要求全局快捷键。
- **待验证项去向**：纳入实施步骤 1、2、3、4、6 的本机验证；WebKitGTK 语音能力作为平台差异单独记录。

## 实施跟踪

- 状态：已完成首版实现
- 实际改动文件：
  - `windows/src-tauri/src/main.rs`、`Cargo.toml`、`Cargo.lock`、`tauri.linux.conf.json`
  - `windows/src/core/platform.ts`、`secureStore.ts`、`updateChecker.ts`、`i18n.ts`
  - `windows/src/ui/app.ts`、`windows/tests/platform.test.ts`、`windows/tests/core.test.ts`
  - `scripts/build_linux_appimage.sh`、`scripts/install_linux_user.sh`
  - `README.md`、`README.zh-CN.md`
- 测试结论：`windows` 的 TypeScript 测试 193/193 通过，类型检查和前端构建通过；Linux Rust 单测中 18 个不依赖本地监听的测试通过，2 个需要绑定本地服务的测试被当前受限会话拒绝；`bash scripts/check.sh --lint-only` 与 `git diff --check` 通过。安装脚本已在普通用户临时目录、带空格路径下验证，并对 AppImage 做了解包/运行时版本冒烟检查。
- 环境限制：Tauri 已完成 Rust release 编译并生成 AppDir，但当前环境的 `linuxdeploy`/`appimagetool` 阶段失败，未能稳定产出最终 AppImage；直接启动 AppDir 也因当前受限会话无法初始化 GTK。真实托盘、Secret Service、米家/HA 账号和 AppImage 图形界面验收仍需在可用的 GNOME Wayland 会话中完成。
