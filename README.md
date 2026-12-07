# AI 补全（OpenIDEA 插件）

在 [OpenIDEA](https://openidea.sh) 里用大模型做内联代码补全：光标停下的地方出灰色幽灵文本，`Tab` 接受，继续打字就消失。

走的是各家自己的 **FIM（fill-in-the-middle）** 接口：光标前的代码当前缀、光标后的当后缀，模型只补中间缺的那一段。不需要写提示词，延迟也比 chat 接口低得多。

| 服务商 | 端点 | 备注 |
| --- | --- | --- |
| **DeepSeek** | `POST https://api.deepseek.com/beta/completions` | `prompt` / `suffix` 分两个字段，最省事 |
| **通义千问（百炼）** | `POST https://dashscope.aliyuncs.com/compatible-mode/v1/completions` | prompt 要拼成 `<\|fim_prefix\|>…<\|fim_suffix\|>…<\|fim_middle\|>` |
| **自定义** | `POST {你的端点}/completions` | 任何 OpenAI 兼容服务：vLLM、Ollama、LM Studio… |

> **需要 OpenIDEA 0.1.58 或更新**（插件 API 1.21）。组件按 1.21 的 SDK 构建，比宿主新的组件会被直接拒绝。

## 千问的两个坑（先看这个）

1. **只能用 coder 系列**：`qwen2.5-coder-0.5b/1.5b/3b/7b/14b/32b-instruct`、`qwen-coder-turbo`。
   `qwen3-coder-plus` / `qwen3-coder-flash` 这些新模型走的是 chat 接口，**不支持 Completions 接口**，填了会 422。
2. **只在北京地域开放**：要用华北2（北京）的 API Key。用别的地域的 Key 会 401/403。

## 安装

### 1. 装 Rust（只需一次）

```bash
winget install Rustlang.Rustup
rustup target add wasm32-wasip2
```

国内网络慢的话，装之前先设镜像：

```bash
export RUSTUP_DIST_SERVER=https://mirrors.tuna.tsinghua.edu.cn/rustup
export RUSTUP_UPDATE_ROOT=https://mirrors.tuna.tsinghua.edu.cn/rustup/rustup
```

### 2. 编译

```bash
cd D:/ioi/plug/aicomplete
./build.sh          # cargo build --release --target wasm32-wasip2 + 复制到 dist/
```

> 这台机器没装 VS Build Tools，所以 `rust-toolchain.toml` 把宿主工具链锁成 `stable-x86_64-pc-windows-gnu`（用 PATH 里的 gcc 编译构建脚本），插件本身编到 `wasm32-wasip2`，与宿主工具链无关。
> `crates.io` 直连不通，`.cargo/config.toml` 已把源换成 rsproxy 镜像。

### 3. 让 IDE 认识它

```bash
openidea-plugin link            # 在当前文件夹执行
```

然后在 OpenIDEA 里 **设置 › 插件**，在「为开发而链接」里找到 **AI 补全** → 查看权限 → 允许。

也可以把整个 `aicomplete` 文件夹复制到项目的 `.openidea/plugins/` 下（项目需受信任）。

### 4. 填 Key

**设置 › 插件 › AI 补全** 里有三个 Key 字段，只填你实际用的那个：

| 字段 | 去哪拿 |
| --- | --- |
| DeepSeek API Key | [platform.deepseek.com/api_keys](https://platform.deepseek.com/api_keys) |
| 通义千问 API Key（百炼） | [bailian.console.aliyun.com](https://bailian.console.aliyun.com)（记得选**北京**地域） |
| 自定义端点 API Key | 只有打开「自定义端点也发送 Key」才用得到 |

Key 存在系统钥匙串里，插件代码读不到明文，并且只发给对应确认过的主机。

> ⚠️ 如果装过官方的 **AI Completion**（Ollama/OpenAI 那个），请先禁用它：两个插件都会往光标处塞建议，会打架。

## 选用接口

先在 [第 4 步](#4-填-key) 把各个平台的 Key 填上 —— 填了哪个，插件就认为你拥有哪个。

- **状态栏菜单 →「选用接口」**：只列**现在真能用的**（Key 填了、端点配了），带 `✓` 的是当前在用的，点另一个立刻切过去。没出现在列表里的，就是那个平台还没配好。
- **设置页顶部的「服务商」分段按钮**：持久的选择，三选一（DeepSeek / 通义千问 / 自定义）。

两者的关系：菜单里选的是一次「临时覆盖」，记在插件的 storage 里；**一旦你在设置页动了设置，这条覆盖就作废，以设置页为准**。所以「先在设置里配好我拥有的平台，再在菜单里随手切」不会互相打架。

切到哪个就用哪个的模型和 Key；模型名、端点可以在设置页里各自微调。

## 状态栏

右下角有个图标，文字跟着工作状态变：

| 显示 | 含义 |
| --- | --- |
| （只有图标） | 就绪 |
| `…` | 正在请求补全 |
| `✓` | 最近一次成功（tooltip 里有会话内补全次数） |
| `✕` | 刚失败，tooltip 是原因 |
| `!` | Key 没填或端点没配 |
| `off` | 已关闭 |

点图标弹菜单：

- **AI 补全 · DeepSeek / deepseek-chat** ／ 当前连接状态（DeepSeek 连上后显示余额）
- **选用接口** —— 只列可用的接口，`✓` 是当前那个；一个都没配好时这里显示「还没有可用的接口」
- **关闭补全 / 开启补全** —— 等价于 `Ctrl+Alt+D`
- **检查连接与余额** —— DeepSeek 查 `/user/balance`；千问发一个 1 token 的补全探针；自定义端点查 `/models`
- **查看状态详情** —— 一行里写清模型、端点、Key 是否填了、余额、会话内次数、还有哪些接口可用
- **打开设置…**

IDE 启动后会延迟 1.2 秒自动探一次连接（可在设置里关掉）。

## 设置页

| 设置 | 默认 | 说明 |
| --- | --- | --- |
| 服务商 | DeepSeek | segmented 三选一；改了这里，状态栏菜单里的临时选择就作废 |
| DeepSeek 模型 / 千问模型 | `deepseek-chat` / `qwen2.5-coder-32b-instruct` | 只显示当前服务商的那一项 |
| 千问端点 | 公共端点 | 专属业务空间可换成 `{WorkspaceId}.cn-beijing.maas.aliyuncs.com/compatible-mode/v1`；**换完要去 设置 › 插件 › AI 补全 › 查看权限 批准这个主机**（见下） |
| 自定义模型名 / 端点 / 发送 Key | 空 / 空 / 关 | 只在「自定义」时出现 |
| 启用内联补全 | 开 | 总开关，与状态栏菜单的临时开关是「与」的关系 |
| 单次生成上限 | 128 token | 16–512 滑块 |
| 光标前上下文 | 4000 字符 | 500–8000 滑块；光标后取三分之一 |
| 遇到空行停止 | 开 | 关掉后可能一次补出整个函数 |
| 跳过纯文本与 Markdown | 开 | 省额度 |
| 启动时检查连接 | 开 | |

## 自定义后端

设置页选「自定义」，填端点（OpenAI 兼容的 `/v1` 地址）和模型名：

```
端点：http://localhost:11434/v1       模型：qwen2.5-coder:7b
端点：http://127.0.0.1:8000/v1        模型：/models 里列出的模型名
```

- 本地回环地址走明文 HTTP，不需要 Key。
- 明文 HTTP 的外部主机永远不发 Key。

## 端点换到别的域名之后（千问专属业务空间 / 自建服务）

插件的网络权限是按**主机名**发的，而端点是你填的，插件事先不可能声明所有可能的主机。所以清单里用了 `net:setting:endpointQwen` / `net:setting:endpointCustom`：**IDE 会按设置里那个端点推导出主机名，让你在设置里批准一次**。

换端点后如果状态栏变成 `✕`、原因写着「没有网络权限」：

1. **设置 › 插件 › AI 补全 › 查看权限**，在待批准的主机里批准 `{WorkspaceId}.cn-beijing.maas.aliyuncs.com`；
2. 回来点菜单里的「检查连接与余额」。

批准是记在 IDE 里的、一次就够，改回公共端点也不用撤销。

## 实现要点

- **只在行尾请求**：光标后这一行只剩 `)]}>;,'"\`` 或空白时才发请求，避免在标识符中间瞎猜。
- **上下文截断**：默认光标前 4000 字符、光标后 1333 字符；按字符边界切，不会劈开中文。
- **省额度**：`temperature = 0`、默认 `stop = ["\n\n"]`；用户一打字 IDE 就取消请求（`Error::Cancelled`），取消不算错误、不弹提示。
- **千问特殊处理**：`stop` 里带上 `<|fim_pad|>` 等特殊 token，返回结果里出现这些 token 就截断，避免把模板补出来。
- **失败只说一次**：401 / 402 / 403 / 404 / 422 / 429 / 超时 / 没权限，各给一句「为什么 + 怎么办」。
- **菜单不被长文案撑爆**：失败时菜单里只放一句短原因（「没有网络权限」「Key 无效」），完整解释留在 tooltip 和「查看状态详情」里；菜单的 Header 一律压成单行并截断。
- **接口切换不打架**：菜单里选过的服务商存成 `选了谁 | 当时的设置值`，读的时候和设置页现值比一下，对不上就当没选过 —— 不用订阅设置变更事件也能判断，也不会出现「菜单和设置页各说各话」。
- **能力最小化**：`storage` + 两个 `net:` 主机 + `secrets`，自定义端点走 `net:ask`（可选授权）。

## 目录

```
aicomplete/
├── plugin.toml              清单：能力、命令、provider、状态栏、设置页
├── settings.schema.json     设置页 schema（含按服务商显示的 when 条件）
├── icons/status.svg         状态栏图标
├── Cargo.toml
├── .cargo/config.toml       crates 镜像
├── rust-toolchain.toml      锁 gnu 工具链（本机没有 MSVC）
├── src/lib.rs               全部逻辑
├── vendor/openidea-plugin/  vendored 的 SDK（1.21，与 IDE 0.1.58 对齐）
└── dist/plugin.wasm         构建产物
```

## 排查

| 现象 | 原因 |
| --- | --- |
| 插件详情显示「不兼容 / 需要更新的 IDE」 | 组件 API 版本比 IDE 高，用对应 tag 的 SDK 重新构建 |
| 状态栏 `!` | 当前服务商的 Key 没填，或自定义端点为空 |
| 千问 422 | 模型名不是 coder 系列，或用了不支持 Completions 的 qwen3-coder |
| 千问 401/403 | Key 不是北京地域的 |
| 状态栏 `✕`，提示没网络权限 | 设置 › 插件 › 查看权限，批准那个主机（端点换成别的域名后必做一次） |
| 千问改成专属业务空间后 `✕` | 专属业务空间是 `{WorkspaceId}.cn-beijing.maas.aliyuncs.com`，新主机要在权限页批准；模型名、Key 不变 |
| 一直不弹建议 | 跑一次「查看状态详情」；确认没装其他 AI 补全插件 |
| 自定义端点一直失败 | 先在「检查连接」里做一次 `net:ask` 授权 |
| 插件显示「失败」 | 详情里有原因，日志在 帮助 › 在资源管理器中显示日志 |
