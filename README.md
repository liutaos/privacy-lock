# privacy-lock

Windows 指定窗口防窥锁。Rust 单文件 EXE，不用装 Node / Python，下载直接跑。

只遮挡你选中的程序窗口，不全屏锁屏：**精准遮罩 + 毛玻璃高斯模糊 + PIN 验证**，适合微信、QQ 等需要「随手防窥」的场景。

## 效果预览

| 锁定态（精准遮挡目标窗口 + 高斯模糊） | PIN 验证卡片（毛玻璃 + 抗锯齿圆角） |
|---|---|
| ![锁定效果](docs/locked.png) | ![PIN 验证](docs/pin-card.png) |

![设置界面](docs/settings.png)

## 功能

- **精准遮挡**：按进程名保护指定程序（`EnumWindows` 定位，支持多显示器与高 DPI）；子窗口覆盖标题栏/边框，防止任务视图缩略图泄露
- **毛玻璃 + 高斯模糊**：`PrintWindow` 抓目标窗口做半分辨率三趟盒式模糊，SDF 圆角抗锯齿 + `AlphaBlend` 真玻璃卡片
- **多种锁定触发**：失焦延迟锁定、空闲超时锁定、手动热键锁定、托盘立即锁定
- **PIN 保护**：最少 4 位、不设上限；仅保存加盐 SHA-256 哈希，错误尝试递增退避，拦截粘贴
- **会话制**：输一次 PIN 放行全部受保护窗口，直到再次手动锁定或空闲锁定；另有免 PIN 快捷解锁（可自定义或清空）
- **设置界面**：自绘窗口，扫描本机真实 `.exe` 多选、热键录制/清空、背景图/模糊/暗化/底色调节、开机自启
- **无黑窗启动**：`#![windows_subsystem = "windows"]` + 托盘图标，不弹控制台

## 使用

从 [Releases](https://github.com/liutaos/privacy-lock/releases) 下载 `PrivacyLock.exe`，或自行编译。首次进入设置时设置 PIN（≥4 位），然后从程序列表勾选要保护的程序。仓库不跟踪编译产物，可执行文件只通过 Release 分发。

默认热键（均可在设置里重录或清空）：

| 热键 | 作用 |
|---|---|
| `Ctrl+Alt+Shift+L` | 立即锁定受保护窗口 |
| `Ctrl+Alt+Shift+S` | 打开设置（需 PIN） |
| `Ctrl+Alt+Shift+U` | 快捷解锁（免 PIN） |

托盘图标：「立即锁定」「设置...」「退出（需 PIN）」。

## 编译

```bash
cargo build --release
```

产物在 `target/release/privacy-lock.exe`。已在 Windows 10/11 x64 上构建测试。

## 配置

配置保存在 EXE 同目录的 `privacy-lock.json`（原子写入 + `.bak` 备份）：

```json
{
  "lock_on_blur": false,
  "blur_delay_sec": 0,
  "lock_on_idle": true,
  "idle_minutes": 35,
  "session_unlock": true,
  "protected_processes": ["weixin", "qq"],
  "start_with_windows": false,
  "pin_hash": "<salted sha256 hex>",
  "background_image": "",
  "background_blur": 12,
  "background_dim": 60,
  "acrylic": true,
  "background_color": "10131B",
  "hotkey_lock": "Ctrl+Alt+Shift+L",
  "hotkey_settings": "Ctrl+Alt+Shift+S",
  "hotkey_unlock": "Ctrl+Alt+Shift+U"
}
```

`pin_hash` 是 `privacy-lock-v1:<PIN>` 的加盐 SHA-256，仓库不含真实配置文件，请勿提交自己的 `privacy-lock.json`。

## 安全边界

这是**防窥工具，不是反 Rootkit / 反管理员**：同权限进程可以直接 `TerminateProcess` 或修改配置文件；受 UIPI 保护的管理员进程无法被注入子窗。模糊底是锁定瞬间的窗口快照，不是实时画面。

## 在线演示

`demo.html` 是单文件零依赖的交互演示（实时演示 / 设置界面 / 配置 JSON 三个视图），可直接双击打开。

## License

Apache-2.0，见 [LICENSE](LICENSE)。
