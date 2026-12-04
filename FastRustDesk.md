# FastRustDesk — 构建与部署

改动的技术说明、完整的构建步骤、以及部署时要注意的地方。
项目介绍与功能列表见 [README.md](README.md)。

上游基线：`rustdesk/rustdesk` `11190fa`（v1.4.9）。

---

## 一、几处改动的技术说明

### 0. 三个刻意保持原样的标识

- **bundle identifier 仍是 `com.carriez.rustdesk`。** macOS 的 TCC 授权绑定在
  bundle id + 代码签名的 designated requirement 上。改了它，已授予的屏幕录制、
  辅助功能、麦克风权限全部作废，必须人工到「系统设置」里重新逐项勾选
  ——而远程的机器根本点不到那个授权对话框。
- **cargo crate 名仍是 `rustdesk`。** `librustdesk.dll` / `liblibrustdesk.dylib`
  和 flutter_rust_bridge 的生成文件都是由它产出并按它命名的。
- **配置目录随 `APP_NAME` 走。** 它不只是个标签 —— 还构成 IPC socket 路径和
  配置文件名（`FastRustDesk.toml` / `FastRustDesk2.toml`）。首次启动时若发现
  自己的配置目录不存在，会把上游 `RustDesk` 那份**复制**过来并改名
  （`Config::migrate_legacy_config_dir()`）；复制而非移动，旧目录留着不动。

### 1. ScreenCaptureKit 采集

Apple 在 macOS 14 弃用了 `CGDisplayStream`。新后端在 `libs/scrap/src/sck/`。

**只替换了「流」，没有动 `Display`。** `quartz::Display` 建立在
`CGDisplayPixelsWide` / `CGGetOnlineDisplayList` / `CGDisplayBounds` / `CGDisplayIsMain`
之上，这些都是**当前 API**，而且提供 SCK 拿不到的几何信息。更关键的是，显示器标识仍然是
`CGDirectDisplayID` —— 树里别处依赖这一点（`platform::macos::change_resolution_directly`
会把 `Display::name()` 解析回 display id）。因此 `common/quartz.rs` 只改了 4 行。

`Config` 的字段一一映射到 `SCStreamConfiguration`：

| Config | SCStreamConfiguration |
|---|---|
| `cursor` | `shows_cursor` |
| `letterbox` | `scales_to_fit`（保持宽高比，四周留黑边） |
| `throttle` | `minimum_frame_interval` |
| `queue_length` | `queue_depth` |

**两个行为差异**（都在 `sck/mod.rs` 的注释里写明了原因）：

- 帧在回调里就复制成 BGRA，而不是把加锁的 IOSurface 交出去。老后端在
  `surface_to_bgra` 里反正也要复制一次，所以不亏，而且避免了跨线程持有
  `CVPixelBuffer` 锁。
- `SCFrameStatus` 的 Idle / Blank / Suspended 在回调里直接丢弃。老后端靠整帧
  memcmp 达到同样效果，只是更晚更贵。

`find_display()` **坚持要 CG 主显示器那个确切 id**，不将就别的。显示器重配置期间
SCK 曾报出一个过期 id，随后又拒绝采集它（`No capture source provided`），表现为**永久黑屏**。
现在重试 5 次 × 400ms，仍拿不到就失败，让上层去处理。

### 2. 为什么必须改部署目标

`build.py` 原本硬编 `MACOSX_DEPLOYMENT_TARGET=10.14`，而 SCK 要 12.3+。
Xcode 工程里 6 处配置也一并改了（`Info.plist` 的 `LSMinimumSystemVersion` 由它派生）。

**这个改动上游不可能接受** —— 要上游就得让 SCK 和 CGDisplayStream 两个后端并存 +
运行时判断可用性。本分支只跑在一台 macOS 26.5 的机器上，所以直接替换。

### 3. H265

**官方 1.4.9 本来就会用 `hevc_videotoolbox`**，前提是编译时带 `--hwcodec`。
本分支在这一项上**与官方无差异**，只是确保用对了 feature。

⚠️ 这台机器上**没有 `h264_videotoolbox`**。H265 协商失败会掉回 **VP9 软编**，
而不是 H264 硬编。`examples/pipeline_probe.rs` 里有断言专门盯这一点。

---

## 二、构建

### macOS

```bash
export VCPKG_ROOT=~/vcpkg
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
export PATH="$HOME/flutter/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
export LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
python3 build.py --flutter --hwcodec
```

产物：`flutter/build/macos/Build/Products/Release/FastRustDesk.app`

**前置条件**（都踩过坑，按顺序）：

| 依赖 | 说明 |
|---|---|
| Xcode（完整版） | 只有 Command Line Tools 不行。首次要接受许可：`sudo xcodebuild -license accept`，或打开一次 Xcode.app |
| Rosetta 2 | `sudo softwareupdate --install-rosetta --agree-to-license`。Flutter 3.24.5 的 `gen_snapshot_arm64` **自身是 x86_64 程序** |
| CocoaPods | `brew install cocoapods`（避开 `sudo gem install`） |
| Flutter **3.24.5** | 对齐 CI 的 pin。装在 `~/flutter` |
| vcpkg | 见下 |

**`.cargo/config.toml` 里那条 rpath 不能删**：

```toml
"-C", "link-arg=-Wl,-rpath,/usr/lib/swift",
```

`screencapturekit` crate 会构建 Swift 桥接，链接 Swift 并发运行时。没有这条
rpath，**能编译但一启动就崩**（`@rpath/libswift_Concurrency.dylib` 找不到）。
`/usr/lib/swift` 在磁盘上不存在（`ls` 看不到），它在 dyld 共享缓存里，macOS 12+ 都有。

### Windows 客户端

在一台 Windows 机器上编译（Flutter 桌面端**无法从 macOS 交叉编译**）：

```powershell
$env:VCPKG_ROOT = "D:\Apply\vcpkg"
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
$env:VCPKG_DEFAULT_HOST_TRIPLET = "x64-windows-static"
$env:USE_AOM_391 = "1"
$env:PATH = "D:\Apply\flutter\bin;$env:USERPROFILE\.cargo\bin;C:\Program Files\LLVM\bin;$env:PATH"
cd D:\Apply\RustDesk
python build.py --portable --flutter --skip-portable-pack --hwcodec
```

产物：`flutter\build\windows\x64\runner\Release`，整理到 `D:\Apply\RustDesk\rustdesk\`

⚠️ **`VCPKG_DEFAULT_HOST_TRIPLET` 不能漏**。`vcpkg.json` 把 ffmpeg 声明成
`"host": true`，宿主 triplet 默认是 `x64-windows`（动态），而 `hwcodec` 的
`build.rs` **硬编码**去 `x64-windows-static` 找 `avcodec/avformat/avutil/libmfx`。
两边对不上就是 `cl.exe exit code 2`。

### vcpkg

**必须把 vcpkg 检出到 CI 钉的那个 commit**，不只是 manifest 里的 baseline：

```bash
cd $VCPKG_ROOT
git checkout 120deac3062162151622ca4860575a33844ba10b
./bootstrap-vcpkg.sh -disableMetrics
cd <repo> && $VCPKG_ROOT/vcpkg install --triplet <triplet> --host-triplet <triplet> \
    --x-install-root="$VCPKG_ROOT/installed"
```

工具版本由**检出的 commit** 决定：钉住后它要 PowerShell 7.2.24 / 7zip 24.09 /
ninja 1.12.1；用 master 则要 nasm 3.01，而 **aom 会拒绝 nasm 3.01**
（`Unsupported nasm: multipass optimization not supported`）。

---

## 三、离线构建（构建机连不上 github 时）

若构建机**无法访问 github.com**，而 vcpkg 的下载器**没有超时** ——
被墙的下载表现为**进程挂死**：vcpkg.exe 常驻内存约 17 MB、无 cl/ninja 子进程、
buildtrees 数分钟无文件变动。

做法：在 Mac 上下好，`scp` 过去，重跑（vcpkg 会跳过已完成的包）。

**从日志里读确切文件名** —— vcpkg 对部分文件加哈希前缀：

```
Downloading https://github.com/ip7z/7zip/.../7zr.exe -> 44d8504a-7zr.exe
```

按常规命名放进去它不认。

需要预置的三类：

| 类别 | 内容 |
|---|---|
| vcpkg 工具与源码 | PowerShell 7.2.24、7zip、7zr、ninja、vswhere、strawberry-perl 5.42.0.1、AMF headers、nv-codec-headers、meson，以及 6 个源码 tarball |
| cargo git 依赖（**41 个**） | 打包 `~/.cargo/git/db` 推过去解开。cargo 在**锁定的 rev 已存在于本地 db 时会跳过 fetch** |
| pub git 依赖（**8 个**） | 打包 `~/.pub-cache/git`，解到 **`%LOCALAPPDATA%\Pub\Cache`**（Windows 不用 `~/.pub-cache`） |

源码传输用 `git bundle`（含子模块 `hbb_common`），初始化子模块时要放行 file 传输：

```
git -c protocol.file.allow=always submodule update --init --recursive
```

否则被 git 的 CVE-2022-39253 加固挡住（`transport 'file' not allowed`）。

**通过 SSH 在 Windows 上执行 PowerShell，一律先 `scp` 脚本文件再运行**：

```bash
scp x.ps1 user@host:C:/Users/user/x.ps1
ssh user@host 'powershell -NoProfile -ExecutionPolicy Bypass -File C:\Users\user\x.ps1'
```

内联传会被 cmd 吃掉 `|`、引号和正则，报出 `'win32' 不是内部或外部命令` 这类莫名其妙的错。

---

## 四、部署（macOS 被控端）

```bash
cp -R FastRustDesk.app /Applications/          # 或 ditto，保留签名元数据
codesign --force --deep --sign macrdp-dev --identifier com.carriez.rustdesk /Applications/FastRustDesk.app
open -a FastRustDesk
```

配置密码和直连（**不需要 root，也不需要装服务**）：

```bash
cargo run --release --features hwcodec,flutter --example setup_host -- '<密码>'
```

密码是**加盐哈希**存储的，不能手写进 `FastRustDesk.toml`；这个 helper 走的是 RustDesk
自己的 `Config::set_permanent_password`，同时把 `direct-server` 设成 `Y`。

`rustdesk --password` 这条 CLI 要求 `is_installed() && is_root()`，所以用不上。

### 签名为什么必须固定

**TCC 把权限绑定在应用的 designated requirement 上。** ad-hoc 签名没有稳定身份，
**每次重编译都会掉权限**，表现为：连上了、有画面（屏幕录制碰巧还在）、但**键鼠完全不起作用**
（`AXIsProcessTrustedWithOptions` 和 `InputMonitoringAuthStatus` 双双失败）。

用本机的 `macrdp-dev` 自签证书签名后：

```
designated => identifier "com.carriez.rustdesk" and certificate root = H"fee2a49b..."
```

跨重编译保持不变，**只需授权一次**。`build.py` 里已自动使用该证书，找不到时回退 ad-hoc。

### 需要的三项系统权限

系统设置 → 隐私与安全性：

| 权限 | 作用 | 缺了会怎样 |
|---|---|---|
| 屏幕录制 | 采集 | 黑屏 |
| **辅助功能** | 键鼠注入 | **有画面但控制不了** |
| 输入监控 | 键盘事件 | 键盘异常 |

### 客户端连接

输入框里填 **IP**（如 `192.168.1.10`），不是 ID。

填 ID 会走 RustDesk **公共服务器**，而它现在因滥用问题**要求登录**：

> The connection is not allowed. Due to ongoing scamming and botnet abuse,
> this public server currently requires users to log in before connecting.

填 IP 是**直连**，完全不碰他们的服务器。

---

## 五、验证工具

| 工具 | 用途 |
|---|---|
| `cargo run --example sck_probe` | 枚举显示器，验证 SCK 出帧、几何正确（`len == stride*height`） |
| `cargo run --release --features hwcodec --example pipeline_probe` | 端到端：SCK 采集 → H265 硬编，报 fps / 码率 / 编码耗时 |
| `cargo run -p scrap --features hwcodec --example hw_probe` | 列出本机可用的硬件编解码器 |
| `cargo run --features hwcodec,flutter --example setup_host -- <pw>` | 设密码 + 开直连 |

实测基线（M4 / macOS 26.5，4096×2304，10 秒）：

```
H265 encoder    : hevc_videotoolbox
captured frames : 300  (30.0/s)
encoded units   : 299 (1 keyframes)
bitstream       : 7.65 Mbps
worst encode    : 27.7 ms
```

⚠️ 这些探针需要**运行它们的进程**（终端）拥有屏幕录制权限，否则报
`用户拒绝了应用程序、窗口、显示器捕捉的TCC`。这与 FastRustDesk.app 自身的权限是两回事。

---

## 六、已知问题

- **显示器睡眠/唤醒期间采集会失败。** `CGMainDisplayID` 在那段时间可能变成 **1**，
  而 SCK 的可共享列表里没有这个 id，采集会一直失败到显示器醒来。分辨率也可能
  在几个值之间跳变，代码里对此做了重试而不是把首次答复当真。
- **无 `h264_videotoolbox`**：H265 失败会掉到 VP9 软编，不是 H264 硬编。
- **上游无法合并**：部署目标提到 12.3、直接删掉 CGDisplayStream 后端、提交了生成文件。
- **许可证 AGPL-3.0**：自己改自己用完全没有义务；一旦分发（哪怕只是提供网络服务）就有开源义务。

---

## 七、慢链路调优开关（fast.5 / fast.6）

针对高 RTT、明显丢包的中转链路（例如跨洋）。所有开关都有默认值，不设置也能用；
下面的 `N` 一律表示关闭该项。

### 客户端（fast.5 起）

| 开关 | 位置 | 默认 | 作用 |
|---|---|---|---|
| `fast-video-ack` | 对端配置 `peers/<id>.toml` 的 `[options]` 表 | 开 | 登录时置 `video_ack_required`，每收到一帧回一条 `Misc.video_received`。被控端据此知道帧是否真的送达，不再把几秒的视频堆在 TCP / 中转缓冲里 |

被控端这一侧的确认逻辑是上游原有的（给 Web 客户端用），所以**连原版 RustDesk 被控端也能受益**。
会话日志里的 `video ack required: true/false` 可以核对。

编辑对端 `.toml` 前要先关掉该会话，并且**以 UTF-8（无 BOM）读写**。Windows PowerShell 5 的
`Get-Content` / `Set-Content -Encoding UTF8` 会按系统代码页读、写回时加 BOM，客户端随后判定文件
损坏（`Bad TOML`）并重置成默认值——**已保存的密码会随之丢失**。

### 被控端（fast.6 起）

| 开关 | 默认 | 平台 | 作用 |
|---|---|---|---|
| `fast-video-inflight` | `2` | 全部 | 对回确认的连接允许的在途帧数（1–4）。不回确认的连接固定为 1，即上游行为。3 秒等不到确认就丢帧 |
| `fast-link-cap` | 开 | 全部 | 用相邻两帧确认的间隔估算链路容量（10 秒窗口取次大值，只会低估），**链路饱和时**把码率压到容量的 0.8 倍；不饱和时每 3 秒放开 25%，直到不再起作用 |
| `fast-downscale` | 开 | macOS | 码率封顶低于约 2.5 / 0.9 Mbps（按 1080p 折算）时，ScreenCaptureKit 直接输出 2/3 或 1/2 尺寸（GPU 缩放）。发给客户端的显示几何不变，鼠标映射不受影响。每次切换至少间隔 20 秒，最低 360 行；**只在所有连接都回确认时启用** |
| `fast-relay-mss` | 不设置（关） | macOS / Linux | 被控端→中转这条 TCP 连接的 MSS（536–1460）。大包丢得比小包多、而路径 MTU 又改不了时有用；只影响这一条连接 |

“饱和”的判定需要两个条件同时成立：发送端在一个周期里超过一半时间在等在途帧，**并且**
延迟中位数明显高于最低值。只满足其中一个时（静止画面、抖动的链路）不封顶，避免码率被无谓地一路压低。

另外，fast.6 的 VideoToolbox 零拷贝编码器改码率时直接改会话属性，不再重建会话，
所以 ABR 每次调整不会再额外产生一个关键帧。

### 设置方法

被控端的配置归系统服务所有，**不能直接改文件**，要通过正在运行的服务设置：

```bash
# macOS：一定要带 -H，否则 sudo 保留 HOME，会把用户自己的 FastRustDesk2.toml 改成 root 所有
sudo -H /Applications/FastRustDesk.app/Contents/MacOS/FastRustDesk --option fast-relay-mss 1200
sudo -H /Applications/FastRustDesk.app/Contents/MacOS/FastRustDesk --option fast-relay-mss      # 读取
sudo -H /Applications/FastRustDesk.app/Contents/MacOS/FastRustDesk --option fast-relay-mss ''   # 清除，恢复默认
```

Windows 被控端用管理员权限运行 `FastRustDesk.exe --option <名称> <值>`。设置立即生效，
对下一次会话（`fast-relay-mss` 是下一条中转连接）起作用。

### 怎么看是否生效

被控端日志（macOS：`~/Library/Logs/FastRustDesk/server/`）：

- `link: capture scale 1 -> 0.5 (cap Some(306)kbps)` —— 降分辨率编码切换
- `relay connection to <地址>:<端口> with mss 1200` —— MSS 已设置；内核拒绝时是一条 `TCP_MAXSEG ... refused` 警告，连接照常建立
- `link: blocked=... saturated=...` —— 每 3 秒一次的链路评估（DEBUG 级别）

### 实测与局限

在一条 RTT 约 250 ms、丢包 15–30% 的中转链路上，三组配置交替各测 3 次：默认配置加
`fast-relay-mss 1200` 三次的延迟中位数都在 1.0–1.2 s，而默认配置为 2.1–9.7 s。
但在这种丢包率下，**所有配置都只有 0–2 fps**：时间几乎全花在 TCP 重传上，这些开关能
缩短排队延迟，却不能让画面流畅起来。真正的出路是消除丢包，或者绕开 TCP 中转（UDP 直连）。

测量时有两点要注意：

1. **测的必须是视频真正走的路径。** 多网卡的主机（例如同时连着 VPN 和家宽）去服务器的流量
   未必走你以为的那条线。先在被控端用 `route -n get <服务器地址>` 和 `netstat -an | grep <端口>`
   确认，再在那条路径上 ping。
2. **每一组都先确认真的有视频。** 会话没登录成功时，延迟采样照样会来，但 `speed` 为 0、
   没有编码器；不先过滤，坏样本会被当成“这一组很差”。

## 八、macOS 虚拟显示屏（1.5.0）

没接显示器的 Mac mini / Mac Studio、合盖的 MacBook，macOS 只提供一块低分辨率的占位屏（vendor 为 `unkn`、model 为 `virt`），有时一块都没有。远程连上去画面很糊，或者一直“等待画面传输”。1.5.0 的被控端会在这种情况下创建一块虚拟显示屏，不需要 HDMI 假负载，也不需要第三方工具。

要求：被控端 macOS 14 及以上、已安装（不是便携运行）。控制端升级到 1.5.0 才会上报屏幕尺寸、出现工具栏菜单；旧控制端连进来，自动建屏照样生效，只是用默认分辨率。

### 8.1 默认行为

| 场景 | 被控端怎么做 |
|---|---|
| 没接显示器，有远程会话连入 | 建一块**常驻**虚拟屏：“看起来像”的分辨率等于控制端主屏的逻辑分辨率，默认 HiDPI（像素 ×2）；会话从这块屏开始 |
| 已有常驻屏 | 每次连接都**优先进入常驻屏**（即使同时接着物理屏） |
| 控制端换了屏幕尺寸，且是唯一会话 | 常驻屏跟随新的尺寸（仅当对方上报了尺寸；旧客户端不报，就保持原样） |
| 远程工具栏临时添加的屏 | 最后一个会话结束 30 秒后回收（可改为立即 / 5 分钟 / 不回收） |
| 被控服务或系统重启 | 常驻屏自动重建，身份不变，macOS 记得它的排列 |
| 带宽不足 | 沿用慢链路的降分辨率编码（第七节 `fast-downscale`），长宽比不变 |

像素上限 6144×3840：控制端是 4K、缩放 100% 时，2 倍会超限，自动退回 1 倍（3840×2160）。最多 4 个槽位。**不会拔掉最后一块显示屏**：笔记本失去最后一块屏会立即合盖睡眠，台式机在没有会话时才允许。

### 8.2 管理入口

1. **远程工具栏**（控制端）：`显示器 › 虚拟显示器`。4 个槽位各一个勾选项，后面写着分辨率；常驻屏标“（常驻）”，不能在这里关。“全部拔出”只拔会话屏。切到虚拟屏后，`分辨率` 菜单可以选预设或自定义，被控端会用同一身份重建这块屏；手动改过的常驻屏不再跟随控制端。
2. **被控端设置页**：`设置 › 显示 › 本机虚拟显示屏`。三个开关（无显示器时自动创建 / 允许远程增删 / 新建默认 HiDPI）、回收时间、槽位列表（开关、编辑、删除）。编辑项：名称、分辨率（预设或自定义）、HiDPI、30/60 Hz、常驻、跟随控制端。
3. **菜单栏托盘**：`虚拟显示屏 ▸`，快速开关、全部关闭、管理…（跳到设置页）。托盘打开的屏保留到服务退出。
4. **命令行**，适合 SSH 管理无显示器的机器。用登录用户身份运行，**不要加 sudo**（sudo 保留 HOME，会把用户配置文件改成 root 所有）：

```bash
B=/Applications/FastRustDesk.app/Contents/MacOS/FastRustDesk
$B --vdisplay status [--json]
$B --vdisplay on 2            # off 2 | off all
$B --vdisplay add --res 2560x1440 --hidpi on --persistent --name Studio
$B --vdisplay set 1 --res 1920x1080 --persistent off
$B --vdisplay rm 3
$B --vdisplay opt keep 300    # headless | allow-remote | hidpi | keep
$B --vdisplay probe           # 只检查系统是否支持，退出码 = 失败项数
```

### 8.3 配置项（`FastRustDesk2.toml` 的 `[options]`）

| 键 | 默认 | 含义 |
|---|---|---|
| `mac-vd-headless` | `Y` | 无显示器时自动建常驻屏 |
| `mac-vd-allow-remote` | `Y` | 允许控制端增删（还需要该会话有键鼠控制权限） |
| `mac-vd-hidpi` | `Y` | 新建屏默认 HiDPI |
| `mac-vd-keep` | `30` | 会话屏回收秒数，`0` 立即，`-1` 不回收 |
| `mac-virtual-displays` | `[]` | 槽位配置 JSON（`slot`、`name`、`w`、`h`、`hidpi`、`refresh`、`persistent`、`follow`、`serial`），建议用界面或命令行改 |

### 8.4 架构

```text
控制端                                       被控端 --server 进程（launchd agent）
 LoginRequest.fast_client_display ───────▶ connection.rs ─ on_login() ─┐
 Misc.ToggleVirtualDisplay ──────────────▶ toggle()                     │
 Misc.ChangeDisplayResolution ───────────▶ set_resolution()             ├─▶ vdisplay.rs
 设置页 / --vdisplay ─ IPC "vdisplay-*" ─▶ status_json() / command()     │    期望状态 → reconcile()
 托盘子菜单（同一进程，主线程）────────────▶ status_json_cached()         ┘          │ FFI
                                                                          macos_vdisplay.m
                                                                          （CGVirtualDisplay）
```

- **期望状态 + reconcile**：所有入口只改某个槽位的“需求来源”——常驻（来自配置）、会话（工具栏，按连接记）、本地（托盘 / 命令行）。唯一会创建或销毁显示屏的地方是 `reconcile()`，三种来源叠加不会重复建、也不会误拔。
- **单线程执行者（1.8，D16）**：管理器只属于一个线程 `vd-actor`，入口把工作交给它（`call` 等结果、`post` 不等）；每做完一件事、以及每秒一次的空闲轮，它发布一份快照（是否支持、存活槽位、状态 JSON）。`platform_additions()`、托盘和状态查询只读快照，**永远不会排在一次创建（最长约 3.5 秒）后面**；登录时的 `on_login()` 在 `spawn_blocking` 里跑、最多等 6 秒，超时就先不带虚拟屏登录（显示屏建好后会出现在显示列表里）；改分辨率只排队不等待；连接关闭只投递。FileVault 状态在 `--server` 启动时和之后每 10 分钟后台刷新，登录路径只读缓存。
- 能力通过 `PeerInfo.platform_additions` 上报：`idd_impl = "mac_cgvd"`、`rustdesk_virtual_displays`（存活槽位，复用上游键名）、`mac_vd_slots`（标签）、`mac_vd_allow_remote`。显示器变化时随 `displays_to_msg` 重发，工具栏状态保持同步。
- 虚拟屏的分辨率标成“虚拟显示器分辨率”（0×0 的 original resolution），控制端因此提供自定义分辨率输入。

### 8.5 实现要点（实测得来，macOS 26.5 / 26.6，Apple Silicon）

私有类全部运行时查找（`NSClassFromString` + `respondsToSelector:`），缺失时 `probe` 失败、功能隐藏，不会在加载或首次调用时崩溃。调用顺序参考了 MIT 许可的 BetterDummy（© 2021 Istvan T.）和 Crisp（© 2026 Didrik Galteland），代码是重写的。下面几条与这两个项目的文档说法不同，都在真机上测过（探测工具 `tools/vd-probe/vd-probe.m`）：

1. **物理尺寸决定 macOS 把它当显示器还是电视。** 按 110 PPI 报尺寸时，3840 宽的屏约 40 英寸，系统会弹出控制中心的“屏幕镜像”选择框，没人点的话约 6 秒后以**镜像**上线，而且随尺寸时好时坏。固定报 27 英寸对角线后，10–26 ms 内以扩展屏上线，从未弹框。
2. **创建它的进程必须在主线程处理 NSEvent。** 只跑 runloop 时，本进程永远读不到新屏的模式（`CGDisplayCopyDisplayMode` 为空），也收不到重配置回调，而别的进程看它一切正常。`--server` 主线程的托盘事件循环满足这一点；托盘启动失败时的兜底是 `[NSApp run]`，不是 `CFRunLoopRun()`。
3. **非主线程创建可行**；为防其他系统版本不同，返回 nil 时再到主线程重试一次。
4. `setHiDPI:` 的参数是 32 位无符号整数，不是 BOOL。
5. **创建后要校验并切到目标模式**：同样的声明，Mac mini 上一建好就是 HiDPI，MacBook 上却是 1 倍。切换后等 0.3 秒确认不再变化（Intel 机器上 WindowServer 会在注册中途换掉已生效的模式）。
6. **身份要稳定**：product = `0x5600 | 槽位`，serial 首次随机后持久化。macOS 按 vendor/product/serial 记住排列和模式；Apple Silicon 上 CG UUID 是随机的，不能拿来识别。
7. **无显示器判定**只看在线、非镜像、vendor 不是 0 / 占位值 / 我们自己的屏；**不看 `CGDisplayIsActive`**：屏幕睡眠时内建屏读作 inactive，开着盖的闲置 MacBook 曾因此被误判。合盖时内建屏会直接从在线列表消失。
8. 进程退出或崩溃后，WindowServer 通常在 0.2 秒内回收它创建的屏。**例外（1.6.0 实测）**：虚拟屏是唯一点亮的屏（比如内建屏睡眠）时，创建者即使先销毁再退出，这块屏也会被保留、无人持有，直到别的屏被唤醒。销毁是异步的，用同一身份重建前先等旧屏下线（≤1.5 秒）；仍被孤儿屏占着时换一个新 serial（只丢失 macOS 记住的排列）。1.5.0 在这种身份冲突时会崩溃（`-init` 的强转没告诉 ARC 它会消耗接收者），1.6.0 已修。
9. 每块屏只声明目标像素尺寸（HiDPI 时再加一个 1 倍尺寸）×1–2 个刷新率，远低于 `applySettings:` 约 400 个模式对象的上限。改尺寸就用同一身份重建。

### 8.6 协议扩展

`message.proto`：`LoginRequest` 增加 `ClientDisplayInfo fast_client_display = 1001`（`width`、`height` 为逻辑点，`scale` 为缩放比）。控制端只在远程控制会话里填写：macOS 取主屏像素 ÷ 缩放；Windows 取主显示器（按每显示器 DPI 感知的物理像素）÷（有效 DPI / 96）；Linux 取主屏尺寸；移动端暂不发送。字段号远离上游编号，旧版本忽略它。ID / 中继服务器只转发加密流、不解析 `LoginRequest`，**不需要升级**。

### 8.7 排错与已知限制

- 日志：`~/Library/Logs/FastRustDesk/server/FastRustDesk_rCURRENT.log`，搜 `vdisplay:`。启动时有 `probe N failure(s)`，0 表示系统支持；创建时会打印槽位、尺寸、耗时、模式是否到位。
- `supported: no`：系统低于 macOS 14，或者 Apple 改了私有 API。功能自动隐藏，其他远程功能不受影响。
- 完全关闭：`opt headless off`，再把各槽位 `set N --persistent off` 并 `rm N`。
- 依赖私有 API，系统更新可能让它失效；刷新率仅 30/60 Hz，不支持 HDR；登录窗口（开机未登录）、合盖保持唤醒、睡眠唤醒尚未充分验证。Mac 隐私屏见第九节（1.6.0）。

## 九、1.6.0：远程唤醒、安全重启、访问记录与告警、Mac 隐私屏、成为副屏

五项功能。第 1、3 项需要 **FastRDServer 1.6.0**（服务端）和**已登录的账号**；第 2、4、5 项只要两端都是 1.6.0，不依赖服务器。

### 9.1 设备 API（第 1、3 项的基础）

FastRDServer 1.6.0 在账号接口端口（`<端口>-2`，即 41114 那一个）上实现了上游客户端本来就会调用的 `/api/heartbeat`、`/api/sysinfo`、`/api/audit/*`，另加 `/api/fast/*`。客户端先请求 `GET /api/fast/caps`，确认对方是 FastRDServer 且 `api>=2` 才启用这些功能；连上游服务器或旧版 FastRDServer 时行为与 1.5.0 相同，而且**不再发送审计记录**（旧版 FastRDServer 对它们一律返回 404）。

这个端口是明文 HTTP，完整性靠签名保证：

| 方向 | 签名 | 验证 |
|---|---|---|
| 设备 → 服务器 | 设备自己的私钥（就是注册到 ID 服务器的那对） | 服务器用数据库里的 `peer.pk` 验证；时间戳偏差 ≤ 300 秒，审计记录按 `nonce` 去重 |
| 服务器 → 设备（心跳回复） | 服务器私钥 `id_ed25519` | 客户端用配置项 `key` 验证；不通过就**不执行回复里的任何指令** |

即使签名正确，服务器能远程改的配置项也只有 `fast-blacklist-ids`、`fast-blacklist-ips` 两个，改不了密码、审批方式这类关键设置。

服务端开关：环境变量 `FAST_HEARTBEAT=N` 关闭心跳指令通道（客户端随即回到 1.5.0 行为）；`AUDIT_RETENTION_DAYS`（默认 180）为记录保留天数。

### 9.2 远程唤醒

设备卡片菜单 → **远程唤醒**（离线设备、已登录账号时出现）。流程：

1. 本机先按上游方式在局域网里发唤醒包（目标在同一局域网时直接生效）。
2. 服务器在目标所属账号里挑**同一局域网内在线**的设备当代理：与目标某块网卡同子网 +3 分，公网出口相同 +2 分，代理自己有有线网卡 +1 分，低于 2 分不选，最多选两台。
3. 代理在下一次心跳（≤15 秒）收到指令，对目标的每个 MAC 发 3 轮魔术包（255.255.255.255 和本子网定向广播，UDP 9）。
4. 对话框显示“已排队 → 已由 X 发出 → 设备已上线”，3 分钟未上线判超时。

前提与限制：

- 目标必须先在 1.6.0 上在线过一次，服务器才知道它的网卡（只上报物理网卡，排除本地管理地址的虚拟网卡）。旧设备可在服务器上手工登记：`FastRDServer-utils peer nics <设备ID> <MAC,MAC>`。
- 只能唤醒**插网线**的设备；Apple Silicon Mac 只能从睡眠唤醒（需开启“唤醒以供网络访问”），关机后唤醒不了；Windows 需在 BIOS 和网卡驱动里开启 WOL，“快速启动”会让关机后唤醒失效。
- 代理能力可在被控端关闭：`设置 › 安全 › FastRustDesk 扩展 › 允许本机为同账号设备代发唤醒包`（`fast-wake-proxy`）。

### 9.3 安全重启（FileVault Mac）

开了 FileVault 的 Mac 普通重启后停在开机解锁界面，那里什么程序都不运行，设备会一直离线。1.6.0 的控制端对这类 Mac 点 **重启远程设备** 时，多出 **安全重启（推荐）**：输入这台 Mac 的登录用户名和密码，被控端用 `fdesetup authrestart -delayminutes -1` 设置“下次重启自动解锁一次”（凭据错误会在这一步失败并回报），回复成功后再重启。

- 密码随加密会话传过去，只用这一次：不保存、不进命令行参数、不写日志，用完清零。
- 需要被控端开着“允许远程重启”；`fdesetup` 需要 root，由 root 服务经受保护的 `_service` IPC 执行（只接受同一个 FastRustDesk 二进制、控制台用户或 root 的连接）。
- **意外重启**（断电、系统更新）仍会停在解锁界面。macOS 26 可以在解锁界面用 SSH 密码登录来解锁（第一条命令会卡住，断开重连即可）；计划内的本地重启用 `sudo fdesetup authrestart`。

### 9.4 访问记录、告警、远程断开、黑名单

入口：`设置 › 账户 › 访问记录与提醒`，或设备卡片菜单 → **访问记录**。

- **访问记录**：会话 / 文件 / 告警三类。会话把“连接打开、认证成功、关闭”合成一行：时间、控制端 ID 和名称、IP、认证方式、时长。进行中的会话有 **断开** 按钮，指令经下一次心跳下发（有活动连接时每 3 秒一次，约 3 秒内生效）。
- **提醒**：渠道支持企业微信群机器人、Bark、通用 JSON webhook。默认在“有人连接成功”和“安全告警（如 1 分钟内 6 次密码错误）”时推送，本账号设备之间的连接默认不推送；同一设备、同一控制端 10 秒内的重复事件合并为一条。可发测试消息。
- **黑名单**：账号级，IP（可写网段）和设备 ID。IP 在服务器（对方看到的是“离线”）和被控端两处拦截；ID 由控制端自报、可以伪造，只能挡住如实上报的客户端。也可以在单台设备本地设置这两个配置项，与服务器下发的取并集。
- 服务器命令行：`FastRDServer-utils audit list [--device ID] [--kind conn|file|alarm] [--limit N]`、`audit purge --days N`。

### 9.5 Mac 隐私屏

控制端工具栏的 **隐私模式** 在 Mac 上有两种：

| 模式 | 本地屏幕 | 说明 |
|---|---|---|
| 黑屏（默认） | 全黑 | 物理屏 gamma 置零；远端画面不受影响 |
| 显示提示文字 | 全屏提示“此电脑正在远程维护中，请勿操作” | 屏蔽级窗口，并从屏幕采集里排除，远端看不到它；登录窗口状态下自动改用黑屏 |

两种模式都会拦截本地键鼠（需要“辅助功能”授权）。会话中可以在两种模式之间切换；切换时采集器按新的排除名单重建，远程画面会闪一下，日志里会出现一条 `Error of monitor0 service: excluded windows changed`，属于正常现象。会话结束（包括网络断开）时先锁屏再恢复屏幕，避免本地看到刚才的桌面；可在 `设置 › 安全 › FastRustDesk 扩展` 关闭（`fast-privacy-lock-on-end`），提示文字也在那里改（`fast-privacy-notice`）。FastRustDesk 自己的虚拟屏不会被涂黑；只有虚拟屏的 Mac（没接显示器）会提示无需隐私模式。进程崩溃时 gamma 和键鼠拦截随进程失效，屏幕自动恢复。

### 9.6 成为副屏

设备卡片菜单（对方是 Mac）→ **作为副屏连接…**，选择放在对方主屏的右 / 左 / 上 / 下，以及是否允许本机键鼠操作（默认只看不控）。被控 Mac 新建一块与本机屏幕同样大小的虚拟屏（HiDPI 规则同第八节）并摆到指定位置，本机全屏显示它，效果就像给那台 Mac 多接了一块显示器：在 Mac 上把鼠标或窗口移过去即可。断开后这块屏立即消失，窗口回到 Mac 的主屏。

- 需要被控端允许远程增删虚拟屏（`mac-vd-allow-remote`）和一个空闲槽位（共 4 个）。
- 控制端用一个带时间戳的一次性设备选项（`fast-second-screen`）通知登录流程，60 秒过期，登录时从磁盘读取；会话期间每 30 秒刷新，所以网络抖动后的自动重连仍是副屏。
- “只看不控”只在这个会话窗口里挡住输入：不改动保存的“浏览模式”设置，也不要求被控端禁用键鼠。在工具栏取消“浏览模式”即可操作。
- 被控端只支持 macOS；控制端支持 Windows 和 macOS 桌面版。

### 9.7 协议与配置汇总

- `message.proto`：`ClientDisplayInfo.second_screen = 4`、`placement = 5`；`Misc.fast_auth_restart = 1001`、`fast_auth_restart_result = 1002`。ID / 中继服务器不解析这些字段。
- 被控端配置项：`fast-wake-proxy`（默认开）、`fast-blacklist-ids` / `fast-blacklist-ips`、`fast-privacy-lock-on-end`（默认开）、`fast-privacy-notice`。
- `platform_additions` 新增：`fast_fv`、`fast_authrestart`、`fast_second_screen`；Mac 的 `supported_privacy_mode_impl` 多了 `privacy_mode_impl_macos_notice`。

## 十、1.7.0：由自建服务端分发版本更新

需要 **FastRDServer 1.7.0** 和**带发布公钥编译**的客户端（构建时设置环境变量 `FAST_RELEASE_PUBKEY`；不设置就编不进更新功能，其他功能不受影响）。1.6.0 及更早的设备没有这个功能，要手工安装一次 1.7.0，之后就可以由服务器分发。

### 10.1 用户看到什么

- **主界面横幅**：服务器上有比本机更新的版本时，主界面出现“发现新版本 1.7.x (build)”，点 **查看并更新** 打开对话框，可选 **立即更新** / **稍后** / **跳过此版本**。更新会关闭所有远程会话窗口并重启 FastRustDesk。
- **设置 › 常规 › 软件更新**：**检查更新** 按钮；“有新版本时在主界面提示”（默认开）；“无人值守时自动安装”（默认关，开启后只在每天 02:00–05:00 本地时间、且没有远程会话时安装）。
- **升级此设备**（主控端，已登录账号）：设备卡片菜单 → 显示对方当前版本、服务器最新版本和上次升级结果，点 **立即升级** 下发。被控端在下一次心跳收到，等没有远程会话时下载安装，期间断开一次。对方不在线、已是最新、版本太旧或还没上报版本（< 1.7.0）时会直接提示原因。
- **被远程控制时**：主界面会因“防止远程修改配置”而整体变灰、不能点击（除非开启“允许远程修改配置”），但更新横幅画在遮罩之上，仍可点 **查看并更新**。**立即更新** 会直接安装、不等远程会话结束（对话框已提示会断开会话），所以远程操作员也能自己完成升级，约 1–2 分钟后重连即可；主控端推送和无人值守安装仍等没有会话时才装。
- **Windows 便携版**只提示，不自动安装。

### 10.2 安全与回滚

- 服务器下发的每个版本都带一份**发布签名**的清单；签名用离线保存的发布私钥做，服务器上没有私钥，被攻破的服务器也发不出设备会接受的安装包。明文 HTTP 下的完整性靠这层签名和 sha256。
- 客户端只接受：签名正确、平台一致、build 比本机大、本机 build 不低于清单的 `min_from_build`、大小与 sha256 吻合的包；macOS 还要求包内版本号一致、代码签名有效，且签名身份（designated requirement）和已安装版本相同。**从不自动降级，也没有强制更新。**
- **自动回滚**：新版本启动后要先连上服务器、通过一次签名心跳，才写“健康标记”。macOS 的替换脚本等这个标记最多 5 分钟，没等到就恢复旧版本（失败日志 `/var/log/FastRustDesk-update-failed.log`）；Windows 由计划任务 `FastRustDeskUpdateWatchdog` 做同样的事。结果（`ok` / `failed` / `rolled_back`）上报服务器：新版本写出健康标记后才报 `ok`；本次更新的记录保留 30 分钟，期间若仍被回滚，恢复后的旧版本会改报 `rolled_back`。回滚过的版本 24 小时内不会被无人值守安装重试（手动点击不受限制）。

### 10.3 服务端管理

在服务器上必须先 `cd /home/FastRDSvr/data`（否则找不到数据库），以 `fastrd` 身份运行：

```bash
cd /home/FastRDSvr/data
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release list                 # 已发布的版本
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release status               # 各设备当前 build、渠道、上次升级结果
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release add <manifest.json> <manifest.sig> <文件>
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release target <设备ID> test|stable
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release promote <平台> <build>  # test → stable
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils release withdraw <平台> <build> # 撤回，不再提供
```

- 平台：`macos-arm64`、`windows-x64`。每个平台的 build 号必须严格递增（撤回过的也算）；回滚到旧代码 = 用更大的 build 号重新发布。
- 渠道：`stable` 给所有设备；`test` 只给 `release target` 指定的设备。每个平台每个渠道只保留最近 3 个版本的文件（`/home/FastRDSvr/data/releases/`）。
- 发布公钥放在 `/home/FastRDSvr/data/release.pub`，`release add` 用它提前验签。
- 环境变量 `FAST_UPDATE=N` 关闭整个分发功能。
- 客户端会把服务器能力缓存 1 小时：服务器升级后，设备最长 1 小时后才会出现更新提示（重启设备上的 FastRustDesk 服务立即生效）。

接口（1.7 在明文账号接口端口 41114；1.8 起账号接口改走 HTTPS 41120，更新相关的设备签名接口两个端口都可用）：`POST /api/fast/update/check`、`GET /api/fast/update/file/<平台>/<build>`（支持 Range）、`POST /api/fast/update/report`（以上为设备签名请求）；`GET /api/fast/update/device?id=`、`POST /api/fast/update/push`（需登录）。

### 10.4 其他改动：不允许连接本机自己

在地址簿里点到本机自己的设备卡片（或在 ID 框输入本机 ID）时，以前会连上自己、不断弹出新的连接窗口。1.7.0 起一律提示“不能连接本机自己”，不打开窗口；远程桌面、文件传输、查看摄像头、端口转发、终端、以及 `--connect` / 链接方式都同样拦截。

### 10.5 版本

build 号就是 `flutter/pubspec.yaml` 里 `version: x.y.z+N` 的 `N`，客户端靠它判断新旧。撤回的 build 号不能复用。

**公开发行版没有注入发布公钥，所以没有更新功能。** 要用这套分发，需要：

1. 生成你自己的 ed25519 发布密钥对，私钥离线保存；
2. 构建时把公钥（base64，32 字节原始公钥）放进环境变量 `FAST_RELEASE_PUBKEY`，同一份公钥放到服务器的 `/home/FastRDSvr/data/release.pub`；
3. 用私钥对清单签名，再 `release add`。清单字段和校验顺序以 `src/fast_update.rs` 与服务端 `src/fast.rs` 为准。

本仓库不附带签名工具和发布私钥。

## 十一、1.8.0：安全加固

需要 **FastRDServer 1.8.0** 及以上。

### 11.1 账号与设备 API 改走 HTTPS

- 端口为 `rendezvous 端口 + 4`（默认 **41120/tcp**），服务端进程内用 rustls 终结 TLS，不需要反向代理。
- 客户端校验证书：编译时设置了 `FAST_API_CA`（PEM）就只信任这个 CA，否则按系统公共根证书校验。
  **公开发行版没有设置 `FAST_API_CA`**，服务端请用公共 CA 签发、覆盖服务器域名的证书（acme.sh / Let's Encrypt 的输出可以直接用）。
  用私有 CA 时，CA 证书建议加 nameConstraints 只允许你的域名，并用它重新编译客户端。
- **服务器地址必须填域名。** 证书签给域名，按 IP 配置的设备连不上账号接口。
- 明文端口（41114）可以由服务端按阶段收窄：先只保留心跳和版本分发相关的少数接口，最后完全关闭。
  1.7 及更早的客户端只会用明文端口，收窄前要先把它们升级到 1.8+。

### 11.2 登录与凭证

- 登录口令在 HTTPS 之外再用 libsodium sealed box 加密到服务端公钥；服务器保存的令牌是哈希。
- 设备与账号的绑定由设备私钥签名；服务器下发的能力（caps）带签名。
- 同账号免密改用 rendezvous 证明：信令链路上只带单独的 rdv 凭证，不再携带 API 令牌。

### 11.3 其他

- 更新安装加 root / SYSTEM 侧的健康标记，失败自动回滚。
- 提醒地址（webhook 等）由用户填写、服务器去请求，加了 SSRF 防护：只允许 http/https，拒绝内网与保留地址。
- FileVault 安全重启：10 分钟内失败 5 次锁定 20 分钟。
- 错误模型与失败原因统一；本分支新增的界面词条缺任何一种语言时测试会失败。

## 十二、1.9.0：网络

需要 **FastRDServer 1.9.2** 及以上（中继 UDP、中继报告另一段往返）；设备名称需要 **1.9.3**。
服务端防火墙要放行 **41117/udp**（与中继 TCP 同端口号）。

### 12.1 私网候选直连

被控端在打洞响应和中继响应（字段 1001/1002）里附带私网地址候选（RFC1918 + 100.64/10，最多 4 个）和 16 字节口令；主控端拿候选和中继赛跑，连上后先发前导 `FRC1||secret`。私网连接 MSS 钳制为 1240（VPN 路径 MTU 偏小又不回 ICMP 时，大包会被静默丢弃）。中继先连上时给私网路径 500 ms 宽限。

### 12.2 KCP over UDP

- **私网候选**走 KCP，带 XOR FEC（每 4 个数据报 1 个校验包）。本地 15% 丢包测试中 p50 延迟从 181 ms 降到 93 ms。
- **中继**两段各跑一个 KCP，走和中继同一端口号的 UDP（41117/udp）；中继段 FEC 默认关闭。

### 12.3 按实测选路

两条 KCP 路径都连上后，同时各发 160 个 1000 字节的探测包（约 3.2 Mbps，0.4 秒），比较丢包、往返和排队；中继在探测回复里带回另一段的往返，用来算中继全程往返。中继在以下任一情况胜出：丢包少 5 个百分点以上；丢包不多于私网且全程往返不到私网一半；私网排队明显更严重。

候选地址都不在本机子网（也就是走 VPN）时更偏向中继：中继只要丢包不多、全程往返最多慢 15 ms 就选中继。原因是 VPN 闲着时探测结果很好，持续跑视频 20–40 秒后可能崩掉，探测看不出来。被控端会记住“走 VPN 进来、又被迫大幅降级”的对端公网地址，24 小时内只走中继，保存在本地配置 `fast-avoid-routed`。

| 配置项 | 取值 | 作用 |
|---|---|---|
| `fast-path-prefer` | `auto`（默认）/ `relay` / `private` | 强制选路 |
| `fast-quality-headroom` | `N` 关闭 | 码率放宽（12.4） |

### 12.4 码率与降级

- **硬上限**：VideoToolbox DataRateLimits 设为目标码率的 1.5 倍（窗口 1 秒）；`TCP_NOTSENT_LOWAT` 128 KB。
- **秒级反应**：连续 3 个回执的排队延迟超过“最低延迟 + max(80, 最低延迟/2) ms”，码率压到拥塞期实际送达量的 0.85 倍；区分排队和丢包重传造成的停顿。
- **送达不足**：80% 以上时间在等回执、送达量不到发送量 30%，持续 3 秒，码率上限设为送达量的 1.2 倍（移动网络上延迟底线一直很高，只看排队延迟不会触发）。
- **码率放宽**：最近 30 秒峰值带宽不低于画质档码率 3 倍、且 10 秒内没降过码率时，上限放宽到 2 倍（不超过“画质最优化”），至少保持 15 秒。
- **先降帧率**：30→20→15→10→5 帧，压力持续时每 4 秒降一级；5 帧停留 10 秒仍不够才把采集降到 0.667、0.5 倍（不低于 360 行）。恢复时先恢复分辨率（最近 30 秒的送达量要超过该档阈值 1.3 倍），再每 10 秒升一级帧率。
- **控制端开关**：显示菜单“允许自动降低分辨率”，关掉后只降帧率（`OptionMessage.fast_keep_resolution`）。
- **按窗口编码**：“适应窗口”或缩放小于 100% 时，控制端上报被控屏在窗口里实际显示的物理像素（窗口稳定 1.5 秒、变化超过 5% 才通知），被控端编码不超过它（`OptionMessage.fast_view_size`）。
- 被控端切换采集尺寸前先发一次显示器信息，让控制端（包括旧版本）重建解码器；控制端接受等比例的较小帧并拉伸铺满。质量监测窗显示“传输分辨率”。

### 12.5 设备名称与地址簿

- **设置 › 常规 › 设备名称**：留空用主机名，最多 32 个字，回车或离开输入框即保存，主页在 ID 上方显示。存为配置项 `fast-device-name`，由被控进程放进设备签名的 `/api/sysinfo`（字段 `fast_name`），改名立即重新上报；服务端在设备列表里以 `PeerBrief.name` 返回。
- **显示顺序**（地址簿、可访问设备）：本机起的别名 → 设备名称 → 主机名 → ID。地址簿里自动填的别名（空、主机名，或本机上次自动填的值）跟随设备名称更新，手动别名不动。
- **隐藏“更改 ID”**：开源服务端不支持改 ID；ID 是设备的地址，账号绑定、升级状态、唤醒、审计和各端的地址簿都挂在它上面。
- **刷新时机**：启动和登录后、切到地址簿或“可访问设备”页签及点刷新、主窗口可见时每 10 分钟。拉取同一时间只跑一次，期间的请求合并成一次补跑；补录前先等其他读取结束并重读服务器上的地址簿，新增和别名跟随在本地合并后只写回一次，写回前核对条目数没有减少。地址簿不显示本机自己。

### 12.6 Windows：停止服务后的升级

“停止服务”会删掉系统服务，此时更新目录只能由 SYSTEM 服务管理，下载会失败。现在下载前就判断并给出原因，更新对话框提供“启动服务并更新”，装好服务、窗口重启后自动继续。推送和无人值守升级只能上报原因。
