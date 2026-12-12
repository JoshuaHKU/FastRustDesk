**中文** | [English](README-EN.md)

> **⚠️ 本仓库已停止维护，项目已迁移到 [QuickRemoteDesk](https://github.com/JoshuaHKU/QuickRemoteDesk)。**
>
> FastRustDesk（客户端）与 FastRDServer（服务端）已合并为 QuickRemoteDesk：客户端更名为 **QRDesk**，服务端更名为 **QRDeskServer / QRDeskRelay**，版本从 1.0.0 重新开始。新版在 macOS CPU 占用、低带宽传输、虚拟显示屏、IPv6 直连等方面有大幅改进。请到 [QuickRemoteDesk Releases](https://github.com/JoshuaHKU/QuickRemoteDesk/releases) 下载，并按其文档全新部署服务端。
>
> 本仓库保留为只读归档，v1.9.0 是最后一版。

# FastRustDesk

**Windows ↔ macOS 互控的自建远程桌面**，基于 [RustDesk](https://github.com/rustdesk/rustdesk) v1.4.9 的**非官方分支**。

配套服务端：**FastRDServer**（同一作者，另一个仓库）—— 两者搭配才是完整的一套。

---

> ### ⚠️ 非官方分支声明
>
> 本项目是 RustDesk 的**非官方个人分支**，与 RustDesk 官方、Purslane Ltd
> **没有任何关联**，未获其认可或背书。`RustDesk` 是 Purslane Ltd 的商标；
> 本项目名称中出现该词仅用于说明血缘关系。
>
> 这是**个人自用**的改造版：**不提供商业支持**，**不承担任何担保**，
> 不保证适用于任何特定用途。请自行评估后使用。
>
> 遇到问题请**不要**向 RustDesk 官方反馈——那不是他们的代码。

---

## 这个分支解决什么问题

一台 Mac 和几台 Windows，想要**不经第三方服务器**地互相远程控制，并且**画面流畅、
被控端不烫手**。

官方版在这个场景下有三个具体障碍，本分支逐一处理了：

| 障碍 | 本分支的做法 |
|---|---|
| macOS 被控端 CPU 占用高（5K 屏满负载 45%+） | 采集与编码链路重写，**降到 9%** |
| macOS 采集用的 `CGDisplayStream` 已被 Apple 弃用 | 换成 **ScreenCaptureKit** |
| 自建服务器时「可访问的设备」页只能显示一个登录按钮（那是商业版功能） | 改为**直接向自建服务器查询设备列表**，点击即连 |

在此之上还加了自建环境下真正好用的几项：账号分组、同组免密、地址簿自动补全。

## 主要改进

### 1. macOS 被控端 CPU 占用降到 1/5

实测同一台 5120×2880 的 Mac、同一负载、同一会话：**45.6% → 9.0%**。

| 改动 | 省下了什么 |
|---|---|
| **直接采集 NV12**，不再采 BGRA 再用 CPU 转 | 每帧 1470 万像素的色彩空间运算；缓冲区 59 MB → 22 MB |
| **VideoToolbox 零拷贝编码**：IOSurface 直送编码器 | 像素全程不经 CPU |
| 布局吻合时把采集缓冲区直接交给编码器 | 每帧 22 MB 读 + 22 MB 写 |
| 去掉与 ScreenCaptureKit 重复的整帧去重 | 每帧 59 MB memcmp + 59 MB 拷贝 |
| 采集帧率上限 60 → 30 | 约一半的回调本来就是白做的 |

零拷贝那条路**不需要 Metal**——`VTCompressionSessionEncodeFrame` 本来就收
CVPixelBuffer / IOSurface。这一点在动手前验证过，省掉了一整套 Metal 管线。

> 静止画面几乎不耗 CPU：ScreenCaptureKit 对无变化的桌面回报 `Idle`，这类帧在
> 回调里就被丢弃。**对比 CPU 时务必制造画面变化**，否则两个版本都是 0。

### 2. macOS 采集换成 ScreenCaptureKit

Apple 已在 macOS 14 弃用 `CGDisplayStream`。新后端在 `libs/scrap/src/sck/`，
最低系统要求因此从 10.14 提到 **12.3**。

顺带修掉了移植中暴露的健壮性问题：显示器睡眠/唤醒时 SCK 会短暂返回空列表，
把首次答复当真会让一次瞬时抖动变成**永久黑屏**；流被停止后上层无感知，
会话会冻结在最后一帧。

### 3. 「可访问的设备」：自建服务器也能用

官方的这个页签是**商业版功能**——数据来自 Server Pro 的 HTTP API，且要求账号登录。
开源服务端没有那个接口，所以自建环境下它永远只是一个登录按钮。

本分支改为**直接通过信令协议向自建服务器查询**：无需登录，列出服务器上的设备，
点击即连。显示名的优先级是 **你起的别名 → 主机名 → ID**。

> 枚举接口**强制校验服务器密钥**。相邻的在线状态查询上游是不校验的——那没问题，
> 因为它只能确认调用方**已知 ID** 的设备状态；枚举不同，不校验的话任何能连到
> 信令端口的人都能把服务器上全部设备的 ID 和 IP 扒下来。

### 4. 账号、分组与同组免密（需搭配 FastRDServer）

- 服务端 SQLite 增加用户表，支持建号／改密／登录
- 同一账号下的设备自动归为一组，「可访问的设备」按组过滤
- **同一账号内的设备互相连接不需要输密码**
- 启动时自动把组内设备补进地址簿

> 同组免密的判定在**服务端**完成，结果随信令下发给被控端。这道放行**位于
> 「手动确认」那道闸之后**——设了必须点同意的机器，同组仍然要点。
> **分组放宽的是密码，不是同意权。**
>
> 代价要说清楚：账号令牌是**持有即可用**的凭证，拿到它就能免密进入该组所有
> 设备，且它在网络上是明文的（只有登录载荷做了加密）。自建自用可以接受，
> 公网暴露则不行。

### 5. 质量监测窗显示 P2P 状态

勾选「显示质量监测」后，右上角小窗新增一行 `P2P: Yes/No`：
**绿色 Yes = 直连**，**橙色 No = 经服务器中继**，灰色 `-` = 连接尚未建立。

中继不是错误，但它多一跳延迟、占服务器带宽。以前只能从工具栏图标的提示文字里
猜，现在一眼可见。

### 6. Windows 安装程序可预置服务器配置

安装程序把服务器地址和公钥编码在**自己的文件名**里，双击即装，装完自动指向你的
服务器，不需要手工填。

> 冒号在 Windows 文件名里非法，所以本分支用 **`+` 代替冒号**来携带端口：
> `host=rd.example.com+41116` → `rd.example.com:41116`。
> 上游只能写裸主机名，对着非默认端口的服务器会静默连错端口。

### 7. 文件传输窗支持两栏间拖拽

在【本地电脑】与【远程电脑】两栏之间直接拖文件或目录即可传输，**拖到某个文件夹
行上就传进那个文件夹**。原来只能选中后点本栏的按钮，目的地永远是对面栏当前打开
的目录，没法指定。

> 上游那两个按钮看着像一对，其实**各管一个方向**：本栏叫「发送」、对面栏叫
> 「接受」，代码是同一段，方向由是哪一栏的 controller 发起决定。想把远程文件取
> 回本地，要在**远程那一栏**选中再点它自己的「接受」——这一点相当反直觉。

顺带修了一个上游缺陷：从资源管理器/访达往远程栏拖文件，原本会去请求**远程机器**
发送一个本地路径，任务必然失败；现在按手势语义正确地上传。

### 8. 关闭了上游的版本更新检查

**本分支不会向 RustDesk 官方检查更新，也不会联网询问版本。** 这是有意为之，不是缺陷。
（1.7 起可以改由**你自己的服务器**分发更新，见第 12 条；公开发行版不带这项功能。）

上游的检查把线上最新版和 `crate::VERSION` 比大小，而本分支的版本号停在它的上游
基线，于是**任何更新的上游版本都会被永久报成「有更新」**。而那个更新装不得：下
载的是原版 RustDesk，macOS 上还会**以 root 身份**安装，直接覆盖本分支及其全部改
动。挡在中间的只有默认关闭的 `allow-auto-update` 一个开关。

它还会在每次启动时向 `api.rustdesk.com` 发请求，这与自建服务器的初衷相悖。

> 关闭点在 `do_check_software_update()`——横幅、自动更新定时器、macOS root 服务
> 三条路径都汇聚于此。后两条**绕过**了设置里的「启动时检查软件更新」选项，所以
> 只取消那个勾选是不够的，这也是本分支直接在代码层关闭的原因。
>
> 要恢复，删掉 `src/common.rs` 和 `src/updater.rs` 里标注 `LOCAL FORK` 的两段即
> 可，`enable-check-update` 选项本身未改动。

### 9. 慢链路调优（fast.5 / fast.6）

面向高 RTT、有丢包的中转链路：

- **客户端逐帧确认**，被控端不再把几秒的视频堆在缓冲里；对原版 RustDesk 被控端同样有效。
- **被控端按链路容量封顶码率**，低码率时在 macOS 上**降分辨率编码**（GPU 缩放，零拷贝路径不变）。
- VideoToolbox 编码器**调码率不再强制关键帧**。
- 可选的**中转连接 MSS 钳制**，用于大包丢得多、路径 MTU 又改不了的链路。

都有默认值，开关和测量方法见 [FastRustDesk.md 第七节](FastRustDesk.md#七慢链路调优开关fast5--fast6)。

### 10. macOS 虚拟显示屏（1.5.0）

没接显示器的 Mac mini / Mac Studio、合盖的 MacBook，被远程连接时只能看到一块低分辨率的
占位屏，甚至一直“等待画面传输”。1.5.0 的被控端会**自动创建一块虚拟显示屏**，不需要
HDMI 假负载，也不需要第三方工具：

- 分辨率**跟随控制端屏幕**（逻辑分辨率，默认 HiDPI），设为**常驻**，之后每次连接优先进入它；
- 远程工具栏可以再加最多 4 块、改分辨率，会话结束 30 秒后自动回收临时加的屏；
- 被控端本机可在设置页、菜单栏托盘或命令行 `--vdisplay` 管理，适合 SSH 维护无显示器的机器；
- 依赖 macOS 14+ 的私有 API `CGVirtualDisplay`，不可用时功能自动隐藏。

用法、配置项和实现细节见 [FastRustDesk.md 第八节](FastRustDesk.md#八macos-虚拟显示屏150)。
控制端也升级到 1.5.0 才会上报屏幕尺寸、出现工具栏菜单。

### 11. 远程唤醒、安全重启、访问记录与告警、Mac 隐私屏、成为副屏（1.6）

- **远程唤醒**：服务器挑同局域网的在线设备代发魔术包，唤醒睡眠或关机的机器。
- **安全重启**：FileVault Mac 远程重启后能自己回到线上（`fdesetup authrestart`，密码每次输入、不保存）。
- **访问记录与告警**：谁在什么时候连了哪台设备，企业微信 / Bark / webhook 提醒，可远程断开、按 IP / ID 拉黑。
- **Mac 隐私屏**：被控时本机屏幕变黑或显示提示文字，会话结束先锁屏再恢复。
- **成为副屏**：把被控 Mac 当成控制端的扩展屏。

远程唤醒和访问记录需要 FastRDServer 并登录账号。说明见 [FastRustDesk.md 第九节](FastRustDesk.md#九160远程唤醒安全重启访问记录与告警mac-隐私屏成为副屏)。

### 12. 由自建服务器分发更新（1.7）

更新包由你自己的离线发布密钥签名，服务器只负责存放和转发，被攻破的服务器也发不出设备会接受的包。
stable / test 两个渠道，可在主控端“升级此设备”，新版本连不上服务器会自动回滚。
**需要用你自己的发布公钥重新编译客户端**（`FAST_RELEASE_PUBKEY`），公开发行版没有这项功能。
见 [FastRustDesk.md 第十节](FastRustDesk.md#十170由自建服务端分发版本更新)。

### 13. 安全加固（1.8）

账号与设备 API 只走 HTTPS（默认 41120 端口），登录口令额外加密，服务器只存令牌哈希，
同账号免密不再在信令链路上携带令牌。**服务器地址必须填域名**，证书要覆盖这个域名。
见 [FastRustDesk.md 第十一节](FastRustDesk.md#十一180安全加固)。

### 14. 网络：私网直连、UDP 视频通道、按实测选路（1.9）

- 同一局域网或 VPN 内的两台设备**直接走私网地址**，和中继赛跑；
- 私网和中继都可以走 **KCP over UDP**，有丢包时延迟明显更低；
- 两条路都通时**按实测选路**（丢包、往返、排队），VPN 闲时好、跑视频就崩的情况会自动避开；
- 带宽不足时**先降帧率、再降分辨率**，并按控制端窗口大小编码，质量监测窗显示实际传输分辨率；
- **设备名称**由设备自己设置并上报，地址簿和“可访问设备”及时刷新。

需要 FastRDServer 1.9.3，服务器放行 41117/udp。见 [FastRustDesk.md 第十二节](FastRustDesk.md#十二190网络)。

## 搭配 FastRDServer 能得到什么

单独用本客户端 + 官方开源服务端，你得到的是「性能更好的 RustDesk」。
配上 **FastRDServer** 才有完整的一套：

| 能力 | 只有客户端 | 客户端 + FastRDServer |
|---|---|---|
| 自建服务器、不经第三方 | ✅ | ✅ |
| macOS 低 CPU 占用 | ✅ | ✅ |
| 「可访问的设备」列出服务器上的设备 | ✅ | ✅ |
| 账号登录（服务端命令行建号） | ❌ | ✅ |
| 设备按账号分组，只看得到自己的 | ❌ | ✅ |
| **同组设备互连免密** | ❌ | ✅ |
| 地址簿多端同步 | ❌ | ✅ |
| 设备名称、远程唤醒、访问记录与告警 | ❌ | ✅ |
| 中继走 UDP、按实测选路 | ❌ | ✅ |
| 私网直连（同一局域网 / VPN） | ❌ | ✅ |
| 由自己的服务器分发更新（需自行编译） | ❌ | ✅ |

FastRDServer 的详细说明见它自己的 README 与
[INSTALL-FastRDServer-ubuntu.md](INSTALL-FastRDServer-ubuntu.md)。

## 平台支持

| 平台 | 状态 |
|---|---|
| **macOS**（Apple Silicon，12.3+） | 主控 + 被控，性能优化全部生效 |
| **Windows** 10/11 x64 | 主控 + 被控，功能完整 |
| **iOS** 13.0+ | **仅主控**，可编译可运行，见下 |
| Linux / Android | 上游代码保留，**未在本分支测试** |

### iOS

能编出来并装到真机运行，但**只能当主控端**——上游把 `mod server` 和
`mod rendezvous_mediator` 都排除在 iOS 之外，iPhone 无法被控。ffmpeg 的 iOS
配置也只开解码器（`--disable-encoders --disable-videotoolbox`），与此一致。

自行构建要注意三点：

- **先设自己的 Bundle ID 和团队。** 仓库里 `PRODUCT_BUNDLE_IDENTIFIER` 是占位符
  `com.example.fastrustdesk`，`DEVELOPMENT_TEAM` 留空由 Xcode 填。
- **`IPHONEOS_DEPLOYMENT_TARGET=13.0` 必须导出后再 `cargo build`。** rustc 的
  `aarch64-apple-ios` 默认按 iOS 10.0 链接，而 vcpkg 的 aom 按当前 SDK 编，
  10.0 的 libSystem 里没有 `___chkstk_darwin`（iOS 12 才加入），会报一大片
  未定义符号。
- **装 `arm64-ios` 依赖会顺带删掉 `ffmpeg:arm64-osx`。** vcpkg.json 里 ffmpeg 的
  `host: true` 平台条件是 `(... | osx) & static`，目标是 iOS 时判假，manifest
  模式认为不再需要。macOS 构建要用它，装完记得补回来。

用免费 Apple ID 签名时证书 **7 天到期**，到期需重新签名安装。

性能优化是 macOS 采集与编码链路上的，**不会平移到其他平台**；账号、分组、
设备列表、P2P 显示这些是跨平台的。

## 编译

macOS：

```bash
export VCPKG_ROOT=~/vcpkg
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
export PATH="$HOME/flutter/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
python3 build.py --flutter --hwcodec
```

Windows（Flutter 桌面端**无法从 macOS 交叉编译**，必须在 Windows 上编）：

```powershell
$env:VCPKG_ROOT = "D:\vcpkg"
$env:VCPKG_DEFAULT_HOST_TRIPLET = "x64-windows-static"
python build.py --portable --flutter --hwcodec
```

完整前置条件与必须钉住的版本，见 **[FastRustDesk.md](FastRustDesk.md)**。

## 文档

| 文件 | 内容 |
|---|---|
| [FastRustDesk.md](FastRustDesk.md) | 构建与部署：改动的技术说明、完整构建步骤、部署注意事项；第七节慢链路调优，第八节 macOS 虚拟显示屏，第九至十二节 1.6–1.9 |
| [FastRustDesk-SELFHOST.md](FastRustDesk-SELFHOST.md) | 自建服务器的部署与运维 |
| [INSTALL-FastRustDesk-macos.md](INSTALL-FastRustDesk-macos.md) | macOS 客户端安装配置 |
| [INSTALL-FastRustDesk-windows.md](INSTALL-FastRustDesk-windows.md) | Windows 客户端安装配置 |
| [INSTALL-FastRDServer-ubuntu.md](INSTALL-FastRDServer-ubuntu.md) | 服务端安装配置 |
| [CHANGELOG.md](CHANGELOG.md) | 版本说明：每个版本改了什么、为什么 |
| [README-upstream.md](README-upstream.md) | RustDesk 官方原始 README |

文档里所有地址、密钥、设备 ID 都是占位符（`rd.example.com`、
`<YOUR_SERVER_PUBLIC_KEY>` 等），换成你自己的。

## 与上游的关系

基线：`rustdesk/rustdesk` **v1.4.9**（commit `11190fa`）。

**这些改动不适合提交给上游**，也无意提交：提高了 macOS 部署目标、删掉了
CGDisplayStream 后端、改了「可访问的设备」这个商业版页签的语义、
向信令协议加了字段。上游要兼容所有平台、还要给商业版留位置，这些取舍对他们
不成立。

想要官方版请去 [rustdesk/rustdesk](https://github.com/rustdesk/rustdesk)。

## 许可

**AGPL-3.0**，与上游一致 —— 见 [LICENCE](LICENCE)。

作为 AGPL 派生作品，本项目**必须**且**只能**以 AGPL-3.0 发布。
上文「个人自用、不提供商业支持、不承担担保」是作者的**声明**，
**不是**附加的许可条款——AGPL-3.0 不允许附加任何额外限制。

⚠️ **AGPL 的网络条款**：如果你把它改造后**对外提供服务**，就有向使用者
提供对应源码的义务。自建自用没有这个义务。
