#!/usr/bin/env bash
# 重新编译插件并放到 dist/plugin.wasm。
# 改完代码后在 OpenIDEA 的 设置 › 插件 里点「从磁盘重新加载」即可生效。
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release --target wasm32-wasip2
mkdir -p dist
cp target/wasm32-wasip2/release/deepseek_completion.wasm dist/plugin.wasm

# 有官方 CLI 的话顺手校验一遍清单和组件。
if command -v openidea-plugin >/dev/null 2>&1; then
    openidea-plugin check
fi

echo "ok: dist/plugin.wasm ($(wc -c < dist/plugin.wasm) 字节)"
