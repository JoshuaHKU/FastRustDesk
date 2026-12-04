# FastRDServer 自建服务端 — Ubuntu 安装配置说明

`FastRDServer`（ID/信令）+ `FastRDRelay`（中继）+ `FastRDServer-utils`（管理命令行）。
基线 rustdesk-server 开源版 **1.1.17**（AGPL-3.0，上游 commit
`a7736be5e40f85bfc141120dce587e836e5d4b80`），加上本分支的账号、地址簿、设备 API、版本分发和中继 UDP 等功能。
本文对应 **FastRDServer 1.9.3**（配套 FastRustDesk 1.9.0）。更完整的功能说明、环境变量和分阶段收紧明文接口的步骤，
见 FastRDServer 仓库的 README 与 `docs/environment-variables.md`。

> **服务器必须用域名配置。** 1.8 起账号与设备 API 只走 HTTPS，证书签给域名，客户端按 IP 配置的话连不上账号接口。

在 Ubuntu 22.04+ / x86_64 上部署。下文用 `rd.example.com` 指代你的域名，
端口以 `-p 41116` 那一套为例（21116 那套同理，见「二、端口」）。

## 需要的文件

从 FastRDServer 仓库的 GitHub Release 下载 `FastRDServer`、`FastRDRelay`、`FastRDServer-utils` 三个二进制，
以及 `FastRDServer.service`、`FastRDRelay.service` 两个 systemd 单元（加密备份的单元在仓库 `systemd/` 下）。
下文命令假设它们分别放在当前目录的 `bin/` 和 `systemd/` 里。

二进制是 **glibc 动态链接**（非 musl 静态），需要 Ubuntu 22.04 及以上。
更老的发行版请用源码重编。

## 一、部署

```bash
# 1. 系统依赖（WebSocket 端口用到 openssl，不是可选的）
sudo apt-get update && sudo apt-get install -y libssl3 sqlite3 age   # age 只给加密备份用

# 2. 目录与专用账号（端口都 >1024，不需要 root）
sudo useradd --system --no-create-home --shell /usr/sbin/nologin fastrd
sudo mkdir -p /home/FastRDSvr/{bin,data,logs,tls,backup}

# 3. 二进制
sudo install -m 755 bin/FastRDServer bin/FastRDRelay bin/FastRDServer-utils /home/FastRDSvr/bin/
sudo chown -R fastrd:fastrd /home/FastRDSvr/data /home/FastRDSvr/logs /home/FastRDSvr/backup

# 3b. HTTPS 证书（1.8 起必需）：fullchain.pem（叶证书在前）与 key.pem，fastrd 要能读
#     公开发行版客户端按系统公共根证书校验，请用 Let's Encrypt / acme.sh 等公共 CA 签发、覆盖你的域名；
#     acme.sh 的 reloadcmd 可写 `systemctl reload FastRDServer`（重新加载证书，不断开连接）
sudo install -o root -g fastrd -m 640 fullchain.pem key.pem /home/FastRDSvr/tls/

# 4. systemd 单元（先按需改 -r 后面的域名）
sudo cp systemd/FastRDServer.service systemd/FastRDRelay.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now FastRDServer FastRDRelay

# 5. 取公钥（客户端要用）和初始管理员密码
sudo cat /home/FastRDSvr/data/id_ed25519.pub; echo
sudo cat /home/FastRDSvr/data/initial-admin-password; echo
```

启动参数（写在 .service 里）：

```
FastRDServer -p 41116 -r rd.example.com:41117 -k _
FastRDRelay  -p 41117 -k _
```

`-k _` 表示使用工作目录（`/home/FastRDSvr/data`）下的 `id_ed25519` 密钥对，
并**强制客户端持有匹配公钥**。没有公钥的人即使知道域名也用不了这台服务器。
首次启动时若没有密钥对会自动生成。

## 二、端口：只有一个能指定，其余是派生的

`-p` 之外的端口**不能分别指定**，服务端和客户端两侧按同一套公式算：

| 端口 | 协议 | 用途 | 来源 |
|---|---|---|---|
| 41114 | TCP | 账号 HTTP API（登录 / 地址簿同步） | `port - 2` |
| 41115 | TCP | NAT 类型探测（与 41116 比对回报端口，判断锥形/对称） | `port - 1` |
| 41116 | **TCP + UDP** | ID 注册、打洞信令（**UDP 别漏**） | `-p` |
| 41117 | **TCP + UDP** | 中继（打洞失败时兜底）；1.9 起中继也可走 KCP over UDP | relay `-p` |
| 41118 | TCP | WebSocket 版 ID 服务 | `port + 2` |
| 41119 | TCP | WebSocket 版中继 | relay `port + 2` |
| 41120 | TCP | 账号与设备 API（**HTTPS**，1.8 起） | `port + 4`，可用 `FAST_TLS_PORT` 改 |

> ⚠️ **七个端口都要放行，外加 41116、41117 两个 UDP**。41117/udp 漏了，中继照常走 TCP，
> 只是失去 1.9 的 UDP 通道；41120 漏了，账号登录、设备列表、心跳和更新都不通。
>
> 41114 是明文接口，1.7 及更早的客户端靠它登录。所有客户端升到 1.8+ 后，可以用
> `FAST_PLAIN_API=updates` 只保留心跳与版本分发相关的接口，或 `off` 完全关闭。
>
> **41114 最容易漏**。它不在「21115-21119 → 41115-41119」
> 这批平移里。漏了的表现很有迷惑性：远程控制完全正常，只有地址簿登录连不上。
>
> 云主机上真正的准入在**云安全组**，不是机器里的 iptables/ufw ——
> SSH 进去改不了，要去控制台。

## 三、验证部署成功

```bash
systemctl is-active FastRDServer FastRDRelay     # 应为 active active
sudo ss -lntup | grep -E ':411(1[4-9]|20)'       # 应有 9 行（41116、41117 各占 tcp+udp）
sudo tail -f /home/FastRDSvr/logs/FastRDServer.log
```

客户端配好之后，日志里出现 `update_pk <ID> <地址>` 才算真正连通；
也可以查库：

```bash
sqlite3 /home/FastRDSvr/data/db_v2.sqlite3 "SELECT id, created_at FROM peer;"
```

**只看端口在监听是不够的** —— 密钥不匹配的客户端能连上端口，但注册会被拒。

外网可达性要从**外面**测，机器里 `ss` 看到监听不代表安全组放行了：

```bash
for p in 41114 41115 41116 41117 41118 41119 41120; do
  nc -z -w 5 rd.example.com $p && echo "$p ok" || echo "$p BLOCKED"
done
```

## 四、账号

首次启动自动建表并创建管理员 `admin`，**随机初始密码**写在 `data/initial-admin-password`（1.8 起；更早的版本是 admin/admin，升级后请立即改密码）。

```bash
cd /home/FastRDSvr/data
/home/FastRDSvr/bin/FastRDServer-utils user list
/home/FastRDSvr/bin/FastRDServer-utils user add <名字>
/home/FastRDSvr/bin/FastRDServer-utils user passwd admin     # 重置密码
/home/FastRDSvr/bin/FastRDServer-utils user disable <名字>
```

密码以 argon2id13 加盐哈希存储。1.8 客户端走 HTTPS（41120），登录载荷另外用 libsodium
sealed box 加密到服务器公钥。**1.7 及更早的客户端在 41114 上是明文 JSON 登录**，
在全部客户端升级、关闭明文登录之前，不要把 41114 暴露给不必要的来源。

自检：

```bash
cd /home/FastRDSvr/data
sudo -u fastrd /home/FastRDSvr/bin/FastRDServer-utils doctor --domain rd.example.com
```

检查证书能否与私钥配对、是否临近过期、是否覆盖域名等。

## 四之二、版本分发（可选）

服务器可以向设备分发 FastRustDesk 更新，但**客户端要用你自己的发布公钥重新编译**
（`FAST_RELEASE_PUBKEY`），公开发行版没有这项功能。公钥同时放到 `data/release.pub`，
之后用 `FastRDServer-utils release add|list|promote|target|withdraw|status` 管理，
详见客户端仓库 `FastRustDesk.md` 第十节。不用这个功能可设 `FAST_UPDATE=N`。

## 五、从源码重新编译

```bash
git clone https://github.com/JoshuaHKU/FastRDServer.git    # 或解开自己打的源码包
cd FastRDServer
sudo apt-get install -y libssl-dev pkg-config build-essential sqlite3 clang libclang-dev
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
. "$HOME/.cargo/env"
cargo build --release --all-features --locked      # 2 核约 25 分钟
# 产物在 target/release/{FastRDServer,FastRDRelay,FastRDServer-utils}
```

> **1.9 起依赖 kcp-sys，编译时要用 bindgen 生成绑定**，需要 `clang` / `libclang-dev`。若报
> `'stddef.h' file not found`（libclang 找不到自带头文件），设置
> `KCP_SYS_EXTRA_HEADER_PATH=/usr/lib/gcc/x86_64-linux-gnu/<版本>/include`；libclang 不在默认位置时再设 `LIBCLANG_PATH`。

### ⚠️ 编译期需要根目录的 `db_v2.sqlite3`（由 build.rs 自动生成）

sqlx 是**编译期**校验 SQL 的（`sqlx::query!` / `query_as!` 宏），编译时会按
`.env` 里的 `DATABASE_URL=sqlite://./db_v2.sqlite3` 打开这个库读表结构。
少了它，编译会在 `src/database.rs` 上报一片：

```
error: error returned from database: unable to open database file
   --> src/database.rs:83:9
```

看着像运行时问题，其实发生在编译期。仓库里不放这个二进制文件：`build.rs` 会用 `sqlite3`
命令从 `schema.sql` 生成它（所以编译机要装 `sqlite3`）。自己打源码包时要带上 `schema.sql`。
它只用于编译校验，**运行时的库是工作目录下那个**，两者互不相干。

### 联网 vs 离线

本项目有 7 个依赖直接指向 github
（`reqwest / confy / sysinfo / default_net / machine-uid / tokio-socks /
async-speed-limit`）。

- **构建机能访问 github 时**，直接联网编译即可（上面的命令）。
- 若目标机访问不了 github，就要在能访问的机器上
  `cargo vendor`，把 572 个 crate 连源码打包过去，配好 `.cargo/config.toml`
  的 source replace，再 `cargo build --offline`。

### 打包源码时的两个坑

1. **tar 的 exclude 要锚定**：`--exclude='target'` 会匹配任意层级，
   把 `vendor/cc/src/target/` 也排除掉，编译时报
   `failed to open file vendor/cc/src/target/apple.rs`。
   要写 `--exclude='./rustdesk-server/target'`。
2. **在 macOS 上打包必须 `COPYFILE_DISABLE=1`**：否则会带出三万多个 `._*`
   AppleDouble 文件，`ring` 的 build.rs 遍历源码目录撞上不在清单里的
   `._x86asm.pl` 会直接 panic。加 `--no-xattrs` 可顺带压掉 Linux 解包时
   刷屏的 `LIBARCHIVE.xattr.com.apple.provenance` 警告。

### 二进制哈希对不上是正常的

重新编译出的 `FastRDServer` 与归档的二进制**哈希不同**。Rust 默认不做可复现
构建，会把源码绝对路径编进二进制。版本号一致即可，不必追求哈希相同。

## 六、运维

```bash
journalctl -u FastRDServer -f
tail -f /home/FastRDSvr/logs/{FastRDServer,FastRDRelay}.log
systemctl restart FastRDServer FastRDRelay
```

**`/home/FastRDSvr/data/id_ed25519` 是服务器私钥，务必备份且不要外泄。**
丢了等于换服务器身份，所有客户端都得改 Key。
`db_v2.sqlite3`（设备、账号、地址簿、审计、版本记录）、`tls/` 下的证书与私钥、`data/release.pub` 一并备份。
内置的加密备份：把 age **公钥**写进 `data/backup-recipients.txt`，安装并启用 `systemd/fastrd-backup.timer`。

## 七、从旧的 hbbs/hbbr 升级

新单元 `FastRDServer.service` 与旧的 `rustdesk-hbbs.service` 是两个独立单元，
systemd 不会替换，**两套一起跑会抢同一批端口**，表现为随机连不上。

```bash
sudo systemctl disable --now rustdesk-hbbs rustdesk-hbbr
sudo rm -f /etc/systemd/system/rustdesk-{hbbs,hbbr}.service
sudo rm -f /usr/bin/{hbbs,hbbr,rustdesk-utils}
sudo systemctl daemon-reload
```

**数据要搬过去**：上游默认的工作目录是 `/var/lib/rustdesk-server`。
复制前先做一次 WAL checkpoint，否则未落盘的写会丢：

```bash
sudo sqlite3 /var/lib/rustdesk-server/db_v2.sqlite3 "PRAGMA wal_checkpoint(TRUNCATE);"
sudo cp -a /var/lib/rustdesk-server/{id_ed25519,id_ed25519.pub,db_v2.sqlite3} \
           /home/FastRDSvr/data/
sudo chown fastrd:fastrd /home/FastRDSvr/data/*
sudo chmod 600 /home/FastRDSvr/data/id_ed25519
```

搬完核对公钥没变 —— 公钥不变，客户端一个都不用改 Key：

```bash
sudo cat /home/FastRDSvr/data/id_ed25519.pub; echo
```

## 八、注意事项

- `ALWAYS_USE_RELAY=N`（默认）：优先 P2P 打洞，失败才走中继。
  想强制全部走中继（便于排查）设环境变量 `ALWAYS_USE_RELAY=Y`。
- 客户端 NAT 为**对称型**时代码里直接跳过打洞走中继，这不是配置问题。
- **AGPL-3.0**：自建自用无义务；一旦对外提供服务即有开源义务。
