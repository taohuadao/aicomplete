# DeepSeek 补全（OpenIDEA 插件）

在 [OpenIDEA](https://openidea.sh) 里用 **DeepSeek** 做内联代码补全：光标停下的地方出灰色幽灵文本，`Tab` 接受，继续打字就消失。

底层走 DeepSeek 的 FIM（fill-in-the-middle）接口 `POST /beta/completions`：光标前的代码当 `prompt`，光标后的当 `suffix`，模型只补中间缺的那一段。不需要写提示词，延迟也比 chat 接口低得多。

> **需要 OpenIDEA 0.1.58 或更新**（插件 API 1.21）。组件按 1.21 的 SDK 构建，比宿主新的组件会被直接拒绝。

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
> 想用官方 CLI 校验/链接：`cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin`，
> 之后 `openidea-plugin check`、`openidea-plugin link`。

### 3. 让 IDE 认识它

**方式 A：链接（开发用，改完自动重载）**

```bash
openidea-plugin link            # 在当前文件夹执行
```

然后在 OpenIDEA 里 **设置 › 插件**，在「为开发而链接」里找到 **DeepSeek 补全** → 查看权限 → 允许。

**方式 B：放进项目插件目录**

把整个 `aicomplete` 文件夹复制到项目的 `.openidea/plugins/` 下（项目需要是受信任项目），IDE 会自动加载。

### 4. 填 API Key

**设置 › 插件 › DeepSeek 补全 › API Key**，粘贴 `sk-` 开头的 Key（[这里创建](https://platform.deepseek.com/api_keys)）。

Key 存在系统钥匙串里，插件代码读不到明文，并且只会发给 `api.deepseek.com`。

> ⚠️ 如果装过官方的 **AI Completion**（Ollama/OpenAI 那个），请先禁用它：两个插件都会往光标处塞建议，会打架。

## 用法

打开任意文件，正常写代码即可。停下来约半秒，光标处出现灰色建议：

| 操作 | 说明 |
| --- | --- |
| `Tab` | 接受整条建议 |
| 继续打字 | 建议消失，请求被取消 |
| `Ctrl+Alt+D` | 开关补全（`Meta+Alt+D` on macOS） |

## 状态栏

右下角有个 DeepSeek 图标，文字会跟着工作状态变：

| 显示 | 含义 |
| --- | --- |
| （只有图标） | 就绪，等着下一次输入 |
| `…` | 正在向 DeepSeek 请求补全 |
| `✓` | 最近一次成功（tooltip 里有连接方式和本次会话补全次数） |
| `✕` | 刚失败，tooltip 里是原因 |
| `!` | 还没填 API Key |
| `off` | 已关闭 |

点图标弹菜单：

- **DeepSeek 补全 · deepseek-chat** ／ 当前的连接状态（连上后显示余额）
- **关闭补全 / 开启补全** —— 等价于 `Ctrl+Alt+D`
- **检查连接与余额** —— 请求 `/user/balance`，同时验证 Key 是否有效
- **查看状态详情** —— 一次性列出模型、端点、Key、余额、补全次数
- **打开设置…** —— 跳到设置页

IDE 启动后会自动查一次连接（可在设置里关掉），所以 `✓` 和余额在你还没写代码时就已经是准的。

## 设置页

**设置 › 插件 › DeepSeek 补全**，或在状态栏菜单点「打开设置…」：

| 设置 | 默认 | 说明 |
| --- | --- | --- |
| 启用内联补全 | 开 | 总开关，与状态栏菜单的临时开关是「与」的关系 |
| 模型 | `deepseek-chat` | 也可以选 `deepseek-reasoner`（慢，补全基本用不上） |
| FIM 端点 | `https://api.deepseek.com/beta` | 也支持任何 OpenAI 兼容的 `/v1/completions`（本地 vLLM / Ollama），此时不带 Key |
| 单次生成上限 | 128 token | 16–512 滑块，越大越容易一次补一长段 |
| 光标前上下文 | 4000 字符 | 500–8000 滑块；光标后固定取三分之一 |
| 遇到空行停止 | 开 | 关掉后可能一次补出整个函数 |
| 跳过纯文本与 Markdown | 开 | 这些文件里补全多是噪音，跳过省额度 |
| 启动时检查连接 | 开 | IDE 启动后自动查一次余额 |

## 实现要点

- **只在行尾请求**：光标后这一行只剩 `)]}>;,'"\`` 或空白时才发请求，避免在标识符中间瞎猜。
- **上下文截断**：默认光标前 4000 字符、光标后 1333 字符（约 1–1.5K tokens），远低于 FIM 的 4K token 上限；按字符边界切，不会劈开中文。
- **省额度**：`temperature = 0`、默认 `stop = ["\n\n"]`；用户一打字 IDE 就取消请求（`Error::Cancelled`），取消不算错误、不弹提示。
- **失败只说一次**：401 / 402 / 429 / 超时 / 没权限，各给一句「为什么 + 怎么办」，同一原因不重复弹窗。
- **能力最小化**：`storage` + `net:api.deepseek.com` + `secrets`，没有文件读写、没有进程执行。
- **状态栏节流**：只有状态真的变了才重画，不会每次按键都去动 UI。

## 目录

```
aicomplete/
├── plugin.toml              清单：能力、命令、provider、状态栏、设置页
├── settings.schema.json     设置页的 schema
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
| 状态栏一直 `!` | 没填 API Key |
| 状态栏 `✕`，提示没网络权限 | 设置 › 插件 › 查看权限，允许访问 `api.deepseek.com` |
| 一直不弹建议 | 跑一次「查看状态详情」；也确认没装其他 AI 补全插件 |
| 提示 401 / 402 | Key 无效 / 余额不足 |
| 建议质量差 | 试试调小「单次生成上限」，或在长函数里手动触发 |
| 插件显示「失败」 | 详情里有原因，日志在 帮助 › 在资源管理器中显示日志 |
