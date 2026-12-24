//! 云联想：[`lightbookinput_core::Predictor`] 的网络实现，接 OpenAI 兼容的聊天接口（首个目标是 DeepSeek）。
//!
//! 请求在独立线程里发，主线程只往通道里丢请求、从通道里取结果，永远不阻塞输入。
//! 「最新请求优先」：防抖窗口内只发最后一个请求；结果带序号，Core 丢弃过期的。

mod cache;
mod chat_client;
mod cloud_predictor;
mod config;
mod connection;
mod error;
mod prompt;
mod reply;
mod worker;

pub use cloud_predictor::CloudPredictor;
pub use config::PredictConfig;
pub use connection::{ConnectionReport, ConnectionTest};
pub use error::PredictError;
