# 参与说明

ser2mcp 最初是个人使用的小工具，让本地串口能被 AI 助手直接读写。项目保持开放，希望能给有类似需求的人一些帮助；如果你也在使用它，并且有想改进的地方，可以按下面的方式参与。

> 说明：如果改动只是满足个人需求，直接 fork 使用即可，不必提 PR。项目的维护以实际使用需求为主，功能取舍以"对自己有用、对使用者有用"为准，不追求功能数量或贡献规模。

## 环境要求

- Rust 1.88+（edition 2024），CI 另用 Rust 1.88.0 核对最低版本
- Python 3.8+ 用于辅助客户端测试，只依赖标准库
- Linux 构建需要 `libudev-dev`（Debian/Ubuntu：`sudo apt-get install -y libudev-dev`）

## 开发流程

1. Fork 本仓库并 clone 到本地
2. 创建功能分支：`git checkout -b feature/xxx`
3. 提交前确保以下检查全部通过：
   - `cargo fmt --all --check`
   - `cargo clippy --locked --all-targets --all-features -- -D warnings`
   - `cargo test --locked --all-features`
   - `cargo test --locked --all-features --example latency_probe`
   - `python3 -B -m unittest discover -s scripts -v`（Windows 可用 `python`）
   - `cargo doc --locked --no-deps`
4. 提交并 push，然后创建 Pull Request
5. 在 PR 描述中说明改动动机、实现方式与测试情况

## DSH 目录安装验收

普通开发和 CI 只需要 Rust 与 Python。更改 DSH 接入时，先用 `cargo doc --locked --no-deps` 和 `cargo build --locked --release` 生成文档与程序。再运行 `python -X utf8 -B scripts/package_release.py --output target/dsh-check`，输出路径须尚不存在。请只使用可信的本次构建，并校验压缩包后解压。

已安装 DeepSeek Harness 桌面版的开发者可用 [check_dsh.mjs](scripts/check_dsh.mjs) 做离线宿主测试。依次传入 DSH 的 `resources/app` 和解压后包含 `package.json`、`cordis.patch.yml` 的目录。Windows PowerShell 示例中，先让 `$PackageDir` 指向该目录。

```powershell
$App = Join-Path $env:LOCALAPPDATA 'Programs\DeepSeek Harness\resources\app'
$Node = Join-Path $App 'runtime\primary-runtime\dependencies\node\bin\node.exe'
& $Node --expose-internals scripts/check_dsh.mjs $App $PackageDir
```

其他系统可用对应的 Node 运行 `node --expose-internals scripts/check_dsh.mjs "$App" "$PackageDir"`。脚本依赖 DSH 桌面运行库及其自带的 pnpm，验证基线为 `0.3.0-rc.5`。它先隔离 HOME 与 profile，再导入 DSH 模块，只安装临时复制的目录。两轮加载会检查 14 个工具、两份技能、旧技能遮蔽、同名服务冲突、成功与失败结果，最后禁用并移除测试注册。无需模型、串口或个人凭据。测试不会操作现有插件配置，也不验证桌面 UI 和热重载。

## 提交规范

- 提交信息用简洁的中文或英文，说明「做了什么」与「为什么」
- 涉及用户可见行为变化时，同步更新 README 与 CHANGELOG

## 行为准则

请参阅 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。
