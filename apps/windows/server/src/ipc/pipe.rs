//! 命名管道传输：在 `\\.\pipe\lightbookinput` 上服务 DLL 客户端，字节模式，帧由协议 codec 切。
//!
//! 每个应用进程各开一条连接且失焦后连接仍在，所以不能串行服务（新聚焦的应用连不上会阻塞 UI 线程、
//! 触发 TSF 看门狗）：后台接受循环每来一个客户端就新建实例、起一条线程；[`Router`] 不跨线程，
//! 留在调用线程跑工人循环，各连接经通道把消息转给它串行处理。

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows::core::{HRESULT, HSTRING};

use lightbookinput_platform::protocol::{
    ClientMessage, ServerMessage, read_message, write_message,
};

use super::Work;
use crate::dispatch::Router;

pub use lightbookinput_platform::protocol::DEFAULT_PIPE_NAME;

const BUFFER_SIZE: u32 = 64 * 1024;
const MAX_CLIENT_CONNECTIONS: usize = 64;

/// 管道的 SDDL：放行 Everyone / ALL APPLICATION PACKAGES / ALL RESTRICTED APPLICATION PACKAGES，
/// 完整性标 Low。任务栏搜索、设置这类 AppContainer 进程在默认 DACL 下连不上。
const PIPE_SDDL: &str = "D:(A;;GA;;;WD)(A;;GA;;;AC)(A;;GA;;;S-1-15-2-2)S:(ML;;NW;;;LW)";

/// 在命名管道上服务多个客户端。当前线程独占 [`Router`] 跑工人循环，正常不返回。
/// `work` 通道由调用方建（UI 线程也往里投状态条事件），这里拿一份发送端给各连接。
/// 第一个实例带 `FILE_FLAG_FIRST_PIPE_INSTANCE`：已有一个 Server 在跑就建不出来，直接报错退出（两个 Server
/// 会各画一条状态条、各持一份状态）。
pub fn serve_pipe(
    name: &str,
    router: &mut Router,
    sender: Sender<Work>,
    receiver: Receiver<Work>,
) -> io::Result<()> {
    let pipe = HSTRING::from(name);
    let first = match create_instance(&pipe, pipe_security_descriptor(), true) {
        Ok(first) => first,
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32) => {
            return Err(io::Error::other(
                "已有一个 lightbookinput-server 在运行（命名管道被占），本进程退出",
            ));
        }
        Err(error) => return Err(error),
    };
    let limiter = Arc::new(ConnectionLimiter::new());
    thread::Builder::new()
        .name("pipe-accept".to_owned())
        .spawn(move || accept_loop(&pipe, first, sender, limiter))?;
    tracing::info!(pipe = name, "命名管道监听中");
    // 按 Router 的节拍来 tick：在等本地整句模型就几十毫秒一次，否则一秒看一次配置文件。
    // 到点时间是绝对的，不随消息重新计时——前台进程里的 DLL 隔几百毫秒就问一次切模式（SyncMode），
    // 若每收一条消息就重等一秒，tick 永远到不了，热加载与模型接入都会停摆。
    let mut due = Instant::now() + router.next_tick();
    loop {
        let now = Instant::now();
        if now >= due {
            guarded("tick", || router.tick());
            due = Instant::now() + router.next_tick();
            continue;
        }
        match receiver.recv_timeout(due - now) {
            Ok(Work::Client(message, reply)) => {
                // 一条坏消息不能带走工人线程：线程死了进程和托盘还在，但再也没人读管道。
                let handled = guarded("client_message", || router.handle(message)).flatten();
                let _ = reply.send(handled);
            }
            Ok(Work::Status(event)) => {
                guarded("status_event", || router.handle_status_event(event));
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // 处理完消息节拍可能变短了（按键起了防抖）：到点时间只提前不推后
        due = due.min(Instant::now() + router.next_tick());
    }
    Ok(())
}

/// 在工人线程里拦住 panic，返回 `None`；`None` 也正好是「不用回话」。
/// 位置与 backtrace 由 `panic_log::install` 装的 hook 记，这里只补一句拦下了哪件活。
fn guarded<R>(what: &'static str, job: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
        Ok(value) => Some(value),
        Err(_) => {
            tracing::error!(what, "Worker thread caught a panic, carrying on");
            None
        }
    }
}

/// 先在建好的第一个实例上等客户端，之后每建一个实例、等一个客户端连上，就起一条线程服务它。建实例出错才停。
fn accept_loop(name: &HSTRING, first: File, sender: Sender<Work>, limiter: Arc<ConnectionLimiter>) {
    let descriptor = pipe_security_descriptor();
    let mut instance = Ok(first);
    loop {
        let stream = match instance.and_then(wait_client) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::error!(%error, "建管道实例失败，停止接受");
                break;
            }
        };
        let sender = sender.clone();
        let slot = limiter.acquire();
        if let Err(error) = thread::Builder::new()
            .name("pipe-client".to_owned())
            .spawn(move || {
                let _slot = slot;
                serve_connection(stream, sender);
            })
        {
            tracing::warn!(%error, "客户端线程创建失败");
        }
        // 已有连接占满名额时不预建下一实例；等 worker 释放后再恢复监听。
        limiter.wait_for_capacity();
        instance = create_instance(name, descriptor, false);
    }
}

/// 限制同时服务的客户端，避免恶意或失控进程无限创建线程和管道实例。
struct ConnectionLimiter {
    active: Mutex<usize>,
    available: Condvar,
}

impl ConnectionLimiter {
    fn new() -> Self {
        Self {
            active: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>) -> ConnectionSlot {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *active >= MAX_CLIENT_CONNECTIONS {
            active = self
                .available
                .wait(active)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *active += 1;
        ConnectionSlot {
            limiter: Arc::clone(self),
        }
    }

    fn wait_for_capacity(&self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *active >= MAX_CLIENT_CONNECTIONS {
            active = self
                .available
                .wait(active)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

struct ConnectionSlot {
    limiter: Arc<ConnectionLimiter>,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut active = self
            .limiter
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *active = active.saturating_sub(1);
        self.limiter.available.notify_one();
    }
}

/// 转换失败返回 null，退回默认 DACL。描述符建一次、随进程存活。
fn pipe_security_descriptor() -> PSECURITY_DESCRIPTOR {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(PIPE_SDDL),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    };
    if let Err(error) = converted {
        tracing::warn!(%error, "构建管道安全描述符失败，退回默认 DACL（UWP 应用可能连不上）");
        return PSECURITY_DESCRIPTOR::default();
    }
    descriptor
}

/// 建一个实例。句柄交给 `File` 管：对端关闭时 std 把 `ERROR_BROKEN_PIPE` 当 EOF。
fn create_instance(
    name: &HSTRING,
    descriptor: PSECURITY_DESCRIPTOR,
    first: bool,
) -> io::Result<File> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let attributes = (!descriptor.0.is_null()).then_some(&raw const attributes);
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            name,
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            MAX_CLIENT_CONNECTIONS as u32,
            BUFFER_SIZE,
            BUFFER_SIZE,
            0,
            attributes,
        )
    };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// 阻塞等一个客户端连上这个实例。
fn wait_client(stream: File) -> io::Result<File> {
    let handle = HANDLE(stream.as_raw_handle());
    // 客户端在建实例与 ConnectNamedPipe 之间就连上了也算成功。
    if let Err(error) = unsafe { ConnectNamedPipe(handle, None) }
        && error.code() != HRESULT::from_win32(ERROR_PIPE_CONNECTED.0)
    {
        return Err(io::Error::other(error));
    }
    Ok(stream)
}

/// 服务一条连接：读消息 → 转给工人线程 → 写回，直到对端在帧边界关闭或出错。
fn serve_connection(mut stream: File, sender: Sender<Work>) {
    let (reply_sender, reply_receiver) = mpsc::channel::<Option<ServerMessage>>();
    loop {
        let message = match read_message::<_, ClientMessage>(&mut stream) {
            Ok(Some(message)) => message,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(%error, "客户端会话读出错");
                break;
            }
        };
        if sender
            .send(Work::Client(message, reply_sender.clone()))
            .is_err()
        {
            break;
        }
        match reply_receiver.recv() {
            Ok(Some(response)) => {
                if write_message(&mut stream, &response).is_err() {
                    break;
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    let _ = unsafe { DisconnectNamedPipe(HANDLE(stream.as_raw_handle())) };
    tracing::debug!("客户端断开");
}

#[cfg(test)]
mod tests {
    use super::guarded;

    #[test]
    fn a_panicking_job_does_not_escape() {
        assert!(guarded("test", || panic!("boom")).is_none());
        assert_eq!(guarded("test", || 7), Some(7));
    }
}
