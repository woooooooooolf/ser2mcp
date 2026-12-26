//! # ser2mcp
//!
//! **UART 串口 MCP 服务器**：把本地串口设备封装成标准的 [MCP (Model Context Protocol)]
//! 工具，让 AI 助手（Claude Desktop、Cursor 及任何 MCP 客户端）直接读写串口。
//!
//! [MCP (Model Context Protocol)]: https://modelcontextprotocol.io
//!
//! ## 架构
//!
//! ```text
//! ┌──────────────┐  JSON-RPC over stdio  ┌──────────────────┐  串口   ┌──────────┐
//! │ MCP 客户端    │ ◄────────────────────► │ ser2mcp          │ ◄─────► │ UART 设备 │
//! │ (AI 助手)     │                        │ 事件驱动读线程+环形缓冲│         │ (TX-RX)  │
//! └──────────────┘                        └──────────────────┘         └──────────┘
//! ```
//!
//! 核心设计：
//! - **多个串口独立执行**。每次打开建立一个 FIFO 队列和独立读线程。同一连接按入队顺序执行
//!   普通 I/O、匹配、配置与文件发送。查询、清空与取消发送绕过队列。关闭先中止本连接的等待者。
//!   在途驱动操作持有许可直到进度结算完成。异步应用可使用 [`manager::SerialManager::open_configured`]、
//!   [`manager::SerialManager::available_async`] 和 [`manager::PortRequest::clear_async`]。
//! - **上行数据持续囤积、按需拉取**：事件驱动/非阻塞读线程（[`reader`]）把串口
//!   字节流写入有界环形缓冲（[`ring::RingBuf`]），AI 通过 `uart_read` /
//!   `uart_exchange` 在空闲、达到阈值、超时或断线时截获整批字节。
//! - **有界分页**：每条连接保留最近的非空快照。四个接收工具按 `limit_bytes`
//!   返回一页，`uart_read` 续取或按 ID 与偏移重读。清空、关闭和新捕获会使旧 ID 失效。
//! - **断线唤醒**：读线程退出时唤醒接收和传输等待，保留已收到的尾部供读取。
//! - **溢出可检测**：缓冲写满后覆盖最旧数据并累计溢出计数，工具返回值中的
//!   `overflow_delta / overflow_total` 让数据缺口对 AI 可见；
//! - **二进制安全**：MCP 通道只保证文本，二进制数据一律以 hex 字符串传递
//!   （[`hex::encode`] / [`hex::decode`]），`mode="text"` 切换 UTF-8 文本，
//!   `read_mode="text-escaped"`（[`hex::encode_escaped`]）文本为主、
//!   非文本字节、双向控制等字符按原始字节 `\xNN` 转义（终端/日志场景不降级）；
//! - **可限定匹配边界**：`uart_expect` 系列可匹配全部未读缓冲，或用轮到本次操作时的
//!   字节水位只允许新数据触发 pattern；彩色终端可选择在匹配时忽略 ANSI
//!   控制序列，所有模式均保留原始缓冲与 FIFO 消费语义；
//! - **文件流式发送**：`uart_send_file` 在本连接内分片发送并按设定间隔限速（[`sendfile`]），
//!   替代模型逐块 `uart_write`；在相邻非空输出片之间等待，片内每次驱动写入前也检查时限、取消与断线。
//! - **请求与连接绑定**：Rust 调用方通过 `SerialManager::request(port, cancel)` 取得
//!   [`manager::PortRequest`]，再执行一次读、写、交换、配置、匹配或文件发送。
//!   等待期间支持请求取消与连接关闭，驱动已接受的字节仍计入错误进度。
//!
//! ## 模块
//!
//! - [`hex`]    —— hex 编解码
//! - [`ring`]   —— 有界环形缓冲（覆盖最旧 + 溢出计数 + Notify 唤醒 + pattern 查找）
//! - [`reader`] —— 事件驱动/非阻塞读线程（平台适配层）
//! - [`sendfile`]—— 文件流式发送（分块 + base64 编码 + 耗时估算）
//! - [`manager`]—— 串口管理器（打开/重配置/读线程/写/拉取/期待匹配/文件发送）
//! - [`server`] —— MCP 工具层（14 个 `uart_*` 工具 + `ServerHandler`）
//!
//! ## 快速开始
//!
//! ```bash
//! cargo build --release
//! # 注册 target/release/ser2mcp 到任意 MCP 客户端（stdio），详见 README.md
//! ```

#![warn(missing_docs)]

pub mod hex;
pub mod manager;
pub mod reader;
pub mod ring;
pub mod sendfile;
pub mod server;
