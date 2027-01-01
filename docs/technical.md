# 工作原理与构建

[返回 GenshinSwitch 首页](../README.md)

## 从源码构建

在 Windows 上构建前，请安装 Rust 稳定版（MSVC 工具链）、Visual Studio C++ Build Tools、Windows SDK 和 PowerShell 7 或更高版本。运行程序还需要 WebView2。Rust 后端负责网络请求、清单解析、文件校验和读写。Tauri 2 将 `ui/` 中的 HTML、CSS 和 JavaScript 嵌入可执行文件，无需单独安装 Node.js。

在项目根目录运行下面的命令。脚本先运行本地测试，再生成单文件便携版，默认输出到项目下的 `dist\GenshinSwitch.exe`。发布时会先核对暂存副本的 SHA-256，再替换旧程序。

```powershell
pwsh -File .\scripts\build.ps1 -Test
```

`-OutputDirectory` 可以使用绝对路径，或相对于仓库根目录的路径。已有完整的 Cargo 依赖缓存时，可以加上 `-Offline`。

```powershell
pwsh -File .\scripts\build.ps1 -Test -Offline -OutputDirectory '.\dist\portable'
```

## 验证与排查

依赖版本锁定在 `Cargo.lock`。普通测试使用临时目录和合成数据。

```powershell
cargo fmt --all --check
cargo clippy --release --locked --all-targets -- -D warnings
cargo test --release --locked --lib
```

以下可选测试会访问官方接口，下载三个分支的文件清单、示例分片和 B 服官方 SDK。设置 `GS_PREVIEW_ROOT` 后，测试还会以只读方式检查指定的游戏目录。所有写入测试仍在临时目录中进行。

```powershell
$env:GS_PREVIEW_ROOT = 'D:\Games\Genshin Impact Game'
cargo test --release --locked --lib -- --ignored --nocapture --test-threads=2
```

可以直接用准备分发的程序检查游戏目录、切换工作区和配置文件的基础访问权限。该操作不会联网、打开主窗口、启动游戏或改写游戏文件。

```powershell
& '.\dist\GenshinSwitch.exe' --check-access 'D:\Games\Genshin Impact Game' 2>&1 | Out-Host
$LASTEXITCODE
```

退出码 `0` 表示通过，`1` 表示目录、游戏状态或权限检查失败，`2` 表示参数个数有误。界面中的「检测差异」还会检查具体文件的访问权限。

如果构建脚本提示发布文件继承了低完整性标记，可以用 `icacls .\dist` 检查发布目录。Windows 会根据用户和可执行文件的完整性级别限制进程的写入权限。可以通过 `-OutputDirectory` 指定当前用户可写的普通目录。若需保留原位置，请先确认目录仅用于发布，再单独处理该目录的继承标记。构建脚本不会自动请求管理员权限或修改系统权限。参见微软的[强制完整性控制说明](https://learn.microsoft.com/zh-cn/windows/win32/secauthz/mandatory-integrity-control)和 [icacls 文档](https://learn.microsoft.com/zh-cn/windows-server/administration/windows-commands/icacls)。

## 目录与缓存

默认数据目录为 `%LOCALAPPDATA%\GenshinSwitch`。如果无法创建该目录，程序会尝试使用可执行文件所在目录下的 `GenshinSwitch.data`。要更改整个数据目录，请将环境变量 `GENSHINSWITCH_HOME` 设为目标目录的绝对路径。

| 相对位置 | 用途 |
| --- | --- |
| `location.txt` | 上次选择的游戏目录 |
| `task.lock` | 防止多个窗口同时执行写入任务 |
| `webview\` | WebView2 界面数据 |
| `cache-path.txt` | 自定义转服缓存位置，恢复默认后移除 |
| `cache-v1\` | 默认的清单、差异分片和渠道包缓存 |

在界面中更改转服缓存位置时，程序会先检查新位置是否可写。保存成功后，已有的切换计划失效，需重新检测差异。原缓存和其他应用数据不会随之移动。切换过程中的操作记录和备份保存在游戏目录下的 `.genshin-switch` 中。

### 启动校验

打开切换器、手动刷新首页或重新选择游戏目录时，程序会联网查询当前正式版本。如果本地版本与官方版本一致，切换器会在内存中保存主程序的官方校验值。对于 B 服，还会保存官方 SDK 文件清单。退出切换器后，这些数据会被清除。若长时间保持切换器开启，可手动刷新首页以获取最新版本信息。

启动游戏前，切换器会重新读取配置，核对主程序和渠道组件。如果游戏目录、配置、版本或语音包列表发生变化，切换器会重新查询官方信息。转服、修复、恢复文件或清空缓存也会清除内存中的校验数据。如果无法重新获取所需数据，切换器会提示错误并阻止游戏启动。

### 转服资源

- 每次检测转服差异都查询当前官方版本、构建和渠道元数据。持久化缓存以资源类型、官方 MD5 和大小区分文件，读取时按本次官方清单校验。缓存写入失败时仍可正常下载并切换，预下载则要求完整写入。
- 「预计下载」和「缓存节省」按目标分片与所需渠道包的压缩流量估算，不含查询版本、清单和核对原渠道的流量。游戏分片解压后存储，实际磁盘占用可能更大。切换时符合清单的原服分片也可以缓存，供下次切回。
- 预下载按缓存盘的可用空间判断，写入缓存前预留至少 1 GiB。切换还需额外的游戏盘暂存空间。预下载中断后重新检测，可复用已校验的完整分片，未完成的单个分片或渠道 ZIP 需要重新下载。
- 每个切换计划有效期为 15 分钟。预下载和切换使用一次性令牌，预下载成功后更新令牌。计划过期不影响磁盘缓存。

## 文件校验与恢复

1. **确认本地分支。** 检查游戏主程序、数据目录和 `config.ini` 中的渠道、子渠道、`cps` 及版本号。如果配置文件中有多个 `[General]` 段，程序会采用最后一次出现的版本号。渠道、子渠道或 `cps` 的值相互冲突时，程序会停止操作。
2. **对照官方清单。** 将 `getGameBranches` 和 Sophon `getBuild` 绑定到同一正式版本，读取主清单与已安装语音的清单。校验响应、大小、MD5、分片 xxHash64、zstd 解压长度及分片布局。B 服还需核对官方渠道包及其中的 `sdk_pkg_version`。
3. **生成切换计划。** 如果两份清单中某个普通资源的路径和内容都相同，程序会跳过该资源。如果文件内容相同，只有游戏数据目录名不同，程序会在同一磁盘卷内移动已有文件，并检查路径冲突、卷号、文件 ID、文件大小和修改时间。共用资源的完整性检查由官方启动器负责。
4. **准备与提交。** 预览时用现有目录和文件的句柄检查权限，不创建测试文件。提交前复核进程、配置、版本和空间。先在工作区准备目标文件，写入操作记录，再按计划备份原件、替换或迁移文件。配置最后写入。切换时使用目标默认子渠道 0，保留其他配置、换行、BOM 与原始备份。
5. **复验或恢复。** 复查写入的文件、SDK、备份原件和迁移路径。失败时按相反顺序撤销改动，发生外部冲突时保留现场。只出现在弃用列表中的旧文件另行隔离。程序不会递归清空 Data 目录、截图、其他插件或未登记的用户文件。

以游戏 7.3.0 版为例，官服将 `YuanShen_Data/Plugins/PCGameSDK.dll` 列为弃用文件，而 B 服仍需要它。「修复 B 服」只补齐缺失的组件，保留现有文件、子渠道和配置。切换到其他分支时，程序会跳过原服缺失的组件。如果已有组件的内容与官方清单不符，程序会停止操作。

## 官方数据源

| 内容 | 国服及 B 服 | 国际服 |
| --- | --- | --- |
| 版本、渠道包、弃用列表 | hyp-api.mihoyo.com | sg-hyp-api.hoyoverse.com |
| Sophon 构建 | downloader-api.mihoyo.com | sg-downloader-api.hoyoverse.com |
| 游戏与语音资源 | autopatchcn.yuanshen.com | autopatchhk.yuanshen.com |
| 官方封面与资讯 | getAllGameBasicInfo、getGameContent | 同名国际服接口，使用简体中文 |
| 封面、横幅和渠道包 | launcher-webstatic.mihoyo.com | launcher-webstatic.hoyoverse.com、fastcdn.hoyoverse.com |

程序只从允许的官方 HTTPS 地址获取资源，重定向也要通过检查。版本与文件判定依据官方清单，游戏文件不会上传。
