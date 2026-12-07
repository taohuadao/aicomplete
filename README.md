# DeepSeek 补全（OpenIDEA 插件）

在 [OpenIDEA](https://openidea.sh) 里用 **DeepSeek** 做内联代码补全：光标停下的地方出灰色幽灵文本，`Tab` 接受，继续打字就消失。

底层走 DeepSeek 的 FIM（fill-in-the-middle）接口 `POST /beta/completions`：光标前的代码当 `prompt`，光标后的当 `suffix`，模型只补中间缺的那一段。不需要写提示词，延迟也比 chat 接口低得多。

## 安装

### 1. 装 Rust（只需一次）

```bash
# 已经装过 rustup 就跳过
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
./build.sh          # 等价于 cargo build --release --target wasm32-wasip2 + 复制到 dist/
```

> 这台机器没装 VS Build Tools，所以 `rust-toolchain.toml` 把宿主工具链锁成 `stable-x86_64-pc-windows-gnu`（用你 PATH 里的 gcc 编译构建脚本），插件本身编到 `wasm32-wasip2`，与宿主工具链无关。
> `crates.io` 直连不通，`.cargo/config.toml` 已把源换成 rsproxy 镜像。
> 想用官方 CLI 校验/链接：`cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin`，
> 之后 `openidea-plugin check`、`openidea-plugin link`。

### 3. 让 IDE 认识它

**方式 A：链接（开发用，改完点一下就重载）**

```bash
openidea-plugin link            # 在当前文件夹执行
```

然后在 OpenIDEA 里 **设置 › 插件**，在「为开发而链接」里找到 **DeepSeek 补全** → 查看权限 → 允许。

**方式 B：放进项目插件目录**

把整个 `aicomplete` 文件夹复制到项目的 `.openidea/plugins/` 下（项目需要是受信任项目），IDE 会自动加载。

### 4. 填 API Key

**设置 › 插件 › DeepSeek 补全 › API Key**，粘贴 `sk-` 开头的 Key（[这里创建](https://platform.deepseek.com/api_keys)）。

Key 存在系统钥匙串里，插件代码读不到明文，并且只会发给 `api.deepseek.com`。

## 用法

打开任意文件，正常写代码即可。停下来约半秒，光标处出现灰色建议：

| 操作 | 说明 |
| --- | --- |
| `Tab` | 接受整条建议 |
| 继续打字 | 建议消失，请求被取消 |
| `Ctrl+Alt+D` | 开关补全（`Meta+Alt+D` on macOS） |

命令面板（`Ctrl+Shift+A`）里还有：

- **DeepSeek 补全：查看状态** —— 当前开关、模型、端点、Key 是否已填
- **DeepSeek 补全：设置模型** —— 默认 `deepseek-chat`
- **DeepSeek 补全：设置端点 URL** —— 默认 `https://api.deepseek.com/beta`，也支持任何 OpenAI 兼容的 `/v1/completions`（如本地 vLLM / Ollama，此时不带 Key）
- **DeepSeek 补全：恢复默认设置**

## 实现要点

- **只在行尾请求**：光标后这一行只剩 `)]}>;,'"\`` 或空白时才发请求，避免在标识符中间瞎猜。
- **上下文截断**：光标前 4000 字符、光标后 1500 字符（约 1–1.5K tokens），远低于 FIM 的 4K token 上限。
- **省额度**：`max_tokens = 128`、`temperature = 0`、`stop = ["\n\n"]`；用户一打字 IDE 就取消请求，取消不算错误、不弹提示。
- **失败只说一次**：401 / 402 / 429 / 超时 / 没权限，各给一句「为什么 + 怎么办」，同一原因不重复弹窗。
- **能力最小化**：`storage` + `net:api.deepseek.com` + `secrets`，没有文件读写、没有进程执行。

## 目录

```
aicomplete/
├── plugin.toml            插件清单：能力、命令、provider 声明
├── Cargo.toml
├── .cargo/config.toml     crates 镜像
├── src/lib.rs             全部逻辑
├── vendor/openidea-plugin/  vendored 的官方 SDK（WIT + 类型 + mock host）
└── dist/plugin.wasm       构建产物
```

## 排查

| 现象 | 原因 |
| --- | --- |
| 完全没反应 | 设置 › 插件 里看状态是不是「需要授权」，网络权限被拒了 |
| 一直不弹建议 | 先跑「DeepSeek 补全：查看状态」确认 Key 已填、开关是「开」 |
| 提示 401 | Key 错了或过期，重新粘贴 |
| 提示 402 | 账户余额不足 |
| 建议质量差 | 试试换模型，或在长函数里手动触发一次（IDE 会自动取消过慢的请求） |
| 插件显示「失败」 | 设置 › 插件 的详情里有失败原因，日志在 帮助 › 在资源管理器中显示日志 |
