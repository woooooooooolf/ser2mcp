> ser2mcp 以自用为先：如果改动只是满足个人需求，直接 fork 使用即可；愿意分享回来的，提交 PR 就好，不强求。

## 改动内容

请描述本次改动的动机与实现方式。

## 检查清单

- [ ] `cargo fmt --all --check` 通过
- [ ] `cargo clippy --locked --all-targets --all-features -- -D warnings` 通过
- [ ] `cargo test --locked --all-features` 通过
- [ ] `cargo test --locked --all-features --example latency_probe` 和 Python 辅助客户端单测通过
- [ ] 需要时已更新 README / CHANGELOG
