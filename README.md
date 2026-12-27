# GenshinSwitch

Windows 上的非官方《原神》PC 客户端分支切换工具。支持国服官服、哔哩哔哩服和国际服之间切换。只处理本机安装，账号、充值、角色和进度仍归原服务器。国际服的美洲、欧洲、亚洲、港澳台共用同一客户端。

## 使用

拖动封面顶部的空白区域可以移动窗口，双击可在最大化和还原之间切换。右上角提供最小化、最大化或还原、关闭按钮。检测和切换期间可以最小化窗口，关闭按钮会暂时禁用。

1. 双击本地构建的 `dist\GenshinSwitch.exe`。程序会寻找常见的安装目录，也可以用右上角的文件夹按钮选择含 `YuanShen.exe` 或 `GenshinImpact.exe` 的目录。
2. 查看本地渠道与版本。首页联网比对官方正式版和可执行文件，B 服还会核对渠道组件。点右上角图片按钮切换官方静态封面。横幅、公告、活动和资讯在系统浏览器内打开官方链接。
3. 退出游戏，关闭正在更新或修复游戏的启动器。点击「切换分支」，选择目标并检测。预览只读取游戏目录，列出正式版本、下载量、文件数和预计空间。此时关闭对话框不会提交改动。
4. 确认计划后，程序会完整读盘校验，下载并验证变化的资源，再提交文件并复验。扫描大型安装可能需要几分钟。准备阶段可取消，提交和复验时不要关机或启动游戏。
5. 若意外中断，重新打开工具并选择原目录，点击「恢复文件」。恢复完成前请保留游戏目录中的 `.genshin-switch`。出现外部文件冲突时先备份现场，再处理冲突。

使用前建议另外备份重要本地文件。程序没有账号登录功能，不会安装新游戏、执行跨版本升级、下载预载或修改反作弊机制。版本不一致、文件缺失或校验失败时，请使用官方启动器更新或修复。切换完成后可以用「开始游戏」启动已核验的客户端。

## 判定和写入边界

- 本地初筛检查程序、数据目录以及 `config.ini` 的渠道、子渠道、cps 和版本。官方启动器可能追加多个 `[General]`，此时采用最后一个版本并拒绝互相冲突的身份字段。切换到目标默认子渠道 0，保留其他配置、换行、BOM 和原始配置备份。
- 官方 `getGameBranches` 与 Sophon `getBuild` 绑定同一正式版本。取主清单和本机已安装的中、英、日、韩语音清单，校验响应、大小、MD5、分片 xxHash64、zstd 解压长度和分片布局。只允许指定官方 HTTPS 地址，重定向也必须满足条件。
- 客户端共用文件按清单路径和校验值复用。跨区域时内容相同的数据文件在同卷移动。目标 exe 按目标清单独立组装。原分支独有的文件仅在备份和复验通过后清理。不会整体搬走 Data 目录，也不会递归删除其他插件、截图或缓存。
- 渠道包和弃用文件分别来自 `getGameChannelSDKs`、`getGameDeprecatedFileConfigs`。B 服与官服可能共用游戏清单，所以还要核对官方 ZIP 及其中的 `sdk_pkg_version`。当前进程会复用已验证的 B 服索引。B 服首次身份检查可能下载整个 SDK，此流量不计入后续切换计划。只在弃用列表出现的旧文件会额外隔离保留。
- 发布计划在 Rust 后端保留 15 分钟并且只可使用一次。写入前复查游戏进程、配置、版本和空间。事务先写完整操作记录，再依次备份、替换或迁移，配置最后写入。失败时反向撤销。提交后核对目标清单、SDK、被替换的原件和应退役的路径。
- 仅处理上述三个主分支及对应游戏与语音资源。独立编辑器、额外资源、用户模组和未登记文件不参与分支转换。本工具不会自动接管旧版 `.gs-switch` 事务。若旧版有未完成的操作，请在使用新版前完成原版本的恢复。

## 官方数据源

| 内容 | 国服及 B 服 | 国际服 |
| --- | --- | --- |
| 版本、渠道包、弃用列表 | hyp-api.mihoyo.com | sg-hyp-api.hoyoverse.com |
| Sophon 构建 | downloader-api.mihoyo.com | sg-downloader-api.hoyoverse.com |
| 游戏与语音资源 | autopatchcn.yuanshen.com | autopatchhk.yuanshen.com |
| 官方封面与资讯 | getAllGameBasicInfo、getGameContent | 同名国际服接口，使用简体中文 |
| 封面、横幅和渠道包 | launcher-webstatic.mihoyo.com | launcher-webstatic.hoyoverse.com、fastcdn.hoyoverse.com |

程序不使用第三方镜像或内置版本文件表。接口结构或域名变动时会拒绝不受支持的资源。界面使用 WebView2 加载官方图片。目录记录、任务锁和 WebView2 数据默认放在本地应用数据目录的 `cn.aiklo.genshinswitch.desktop` 下。该目录无法创建时使用程序旁的 `GenshinSwitch.data`，也可通过 `GENSHINSWITCH_HOME` 指定独立的绝对路径。游戏文件不会上传。

## 开发与验证

使用 Rust stable MSVC、Visual Studio C++ Build Tools、Windows SDK 和 WebView2。Rust 负责校验、网络、计划、事务与系统交互。Tauri 2 内嵌 `ui/` 下的 HTML、CSS 和 JavaScript，无需 Node 构建。依赖锁定在 `Cargo.lock`，默认最多三个并发构建任务。

```powershell
pwsh -File .\scripts\build.ps1 -Test
# 已有依赖缓存时可加 -Offline
cargo fmt --all --check
cargo clippy --release --locked --all-targets -- -D warnings
cargo test --release --locked --lib
```

普通测试使用临时目录和合成数据。下面的可选测试访问官方 CDN，下载三服清单、示例分片及真实 B 服 SDK。只有显式提供 `GS_PREVIEW_ROOT` 时才额外只读核对本地安装。写入测试始终使用临时模拟目录。

```powershell
$env:GS_PREVIEW_ROOT = 'D:\Games\Genshin Impact Game'
cargo test --release --locked --lib -- --ignored --nocapture --test-threads=2
```

本项目独立开发，与米哈游、HoYoverse、哔哩哔哩无隶属关系。协议与渠道信息参考 FufuLauncher 的分析资料及原项目记录。美术和内容的权利归各自权利人，仓库不含官方游戏文件、原画或渠道包。旧代码保留在独立的 `oldmain` 分支。
