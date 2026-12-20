# spotlight

基于云端 `/v1/spotlight` 打分服务的语义版 `grep` 命令行工具（Rust 实现）。

## 构建

```bash
cargo build --release
```

可执行文件位于 `target/release/spotlight.exe`（Windows）或 `target/release/spotlight`。

## 用法

先设置 API Key（或每次通过 `--api-key` 传入）：

```bash
export SPOTLIGHT_API_KEY="sk-..."
# PowerShell:
# $env:SPOTLIGHT_API_KEY = "sk-..."
```

```bash
# 从管道读取
cat app.log | spotlight "network or timeout error" --score -n

# 直接传入文本参数
spotlight "greeting" $'hello world\nconnection refused\ngood morning' --score --sort

# 从文件读取并输出前 5 条
spotlight "authentication failure" -f server.log -k 5 --score -n

# 只输出匹配行数 / JSON / 静默退出码
spotlight "database error" -f server.log -c
spotlight "database error" -f server.log --json
spotlight "database error" -f server.log -q
```

## 常用参数

- `-t, --threshold <FLOAT>`：分数阈值，默认 `0.5`
- `-k, --top <N>`：只返回得分最高的前 `N` 行
- `--score`：显示分数（如 `[0.923]`）
- `-n, --line-number`：显示原始行号（1-based）
- `--sort`：按分数从高到低排序
- `-v, --invert-match`：反向筛选（低于阈值）
- `-c, --count`：只输出匹配行数
- `-q, --quiet`：静默模式（仅通过退出码返回结果）
- `-f, --file <PATH>`：从文件读取
- `-s, --source <LABEL>`：自定义传给 API 的 `source` 字段
- `--json`：以 JSON 数组格式输出
- `--batch-size <N>`：单次请求最大行数，默认 `100`
- `--max-chars <N>`：单次请求最大字符数，默认 `5000`
- `-j, --concurrency <N>`：并发请求数，默认 `32`
- `--base-url` / `SPOTLIGHT_BASE_URL`：API 基础地址（默认 `https://neartoken.cc`）
- `--api-key` / `SPOTLIGHT_API_KEY`：API Key（**必填**，支持环境变量或参数传入）
- `--model` / `SPOTLIGHT_MODEL`：模型名称（默认 `Whiskers`）

## 退出码

- `0`：至少匹配一行
- `1`：无匹配
- `2`：参数错误或请求失败
