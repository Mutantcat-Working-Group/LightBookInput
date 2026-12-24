//! 后台线程：收请求、防抖、查缓存、发网络请求、回结果。
//!
//! 同一时刻最多一条在途请求；新请求到达时撤销正在飞的组句 / 问字任务，回复晚到也不投递、不缓存。

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use lightbookinput_core::{Prediction, PredictionRequest};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::{AbortHandle, JoinSet};

use crate::prompt::Reply;

use crate::cache::PredictionCache;
use crate::chat_client::ChatClient;
use crate::error::PredictError;

/// 缓存条数。
const CACHE_CAPACITY: usize = 64;

pub struct Worker {
    /// 请求入口。主线程 drop 掉发送端后线程自然退出。
    requests: UnboundedReceiver<PredictionRequest>,

    /// 结果出口。
    responses: Sender<Prediction>,

    /// 网络客户端。
    client: ChatClient,

    /// 防抖窗口。
    debounce: Duration,

    /// 结果缓存。
    cache: PredictionCache,
}

/// 缓存里存的是解析后的回复。
type Cached = Reply;

impl Worker {
    pub fn new(
        requests: UnboundedReceiver<PredictionRequest>,
        responses: Sender<Prediction>,
        client: ChatClient,
        debounce: Duration,
    ) -> Self {
        Self {
            requests,
            responses,
            client,
            debounce,
            cache: PredictionCache::with_capacity(CACHE_CAPACITY),
        }
    }

    /// 阻塞运行直到发送端全部关闭。
    pub fn run(mut self) -> Result<(), PredictError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(self.run_async());
        Ok(())
    }

    async fn run_async(&mut self) {
        let mut pending: Option<PredictionRequest> = None;
        let mut active: Option<(AbortHandle, bool)> = None;
        let mut jobs: JoinSet<(PredictionRequest, Result<Cached, PredictError>, Instant)> =
            JoinSet::new();
        let mut changed = Instant::now();
        loop {
            let has_ready = pending.is_some() && active.is_none();
            let delay = self.debounce.saturating_sub(changed.elapsed());
            tokio::select! {
                biased;
                message = self.requests.recv() => {
                    let Some(request) = message else { return };
                    pending = Some(request);
                    changed = Instant::now();
                    // 新请求到达：正在飞的旧组句 / 问字已经过期，撤销它。
                    if let Some((handle, obsolete)) = &mut active {
                        *obsolete = true;
                        handle.abort();
                    }
                }
                result = jobs.join_next(), if !jobs.is_empty() => {
                    match result.expect("nonempty prediction task") {
                        Ok((request, reply, start)) => {
                            let (_, obsolete) = active.take().expect("active prediction task");
                            if !obsolete {
                                self.finish(&request, reply, start);
                            }
                        }
                        Err(error) => {
                            assert!(error.is_cancelled(), "prediction task panicked: {error}");
                            if active
                                .as_ref()
                                .is_some_and(|(handle, _)| handle.id() == error.id())
                            {
                                active = None;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(delay), if has_ready => {
                    let Some(request) = pending.take() else { continue };
                    let key = PredictionCache::key(&request);
                    if let Some(reply) = self.cache.get(&key) {
                        tracing::debug!(sequence = request.sequence, kind = ?request.kind, "联想命中缓存");
                        self.reply(request.sequence, reply.clone());
                        continue;
                    }
                    let start = Instant::now();
                    let client = self.client.clone();
                    let handle = jobs.spawn(async move {
                        let reply = client.complete(&request).await;
                        (request, reply, start)
                    });
                    active = Some((handle, false));
                }
            }
        }
    }

    fn finish(
        &mut self,
        request: &PredictionRequest,
        result: Result<Cached, PredictError>,
        started: Instant,
    ) {
        match result {
            Ok(reply) => {
                tracing::info!(
                    sequence = request.sequence,
                    elapsed_ms = started.elapsed().as_millis(),
                    words = reply.words.len(),
                    sentence = reply.sentence.is_some(),
                    "联想完成"
                );
                // 空回复不进缓存：模型偶尔什么都不给（问字尤其），缓存住就等于这个问题以后永远没答案，
                // 用户重打一遍也只会命中缓存（2026-09-07 `?mumumu` 就是这么卡住的）
                if !reply.is_empty() {
                    self.cache
                        .insert(PredictionCache::key(request), reply.clone());
                }
                self.reply(request.sequence, reply);
            }
            Err(error) => {
                tracing::warn!(sequence = request.sequence, %error, "联想失败");
            }
        }
    }

    fn reply(&self, sequence: u64, reply: Cached) {
        // 接收端没了说明 Predictor 已经被 drop，线程随后也会退出
        let _ = self.responses.send(Prediction {
            sequence,
            words: reply.words,
            sentence: reply.sentence,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};

    use lightbookinput_core::PredictionKind;

    use crate::config::PredictConfig;

    fn request(sequence: u64) -> PredictionRequest {
        PredictionRequest {
            sequence,
            kind: PredictionKind::Compose,
            before: String::new(),
            after: String::new(),
            pinyin: "kai'fa".into(),
            letters: "kaifa".into(),
            syllables: 2,
            candidates: Vec::new(),
            guess: String::new(),
            max_items: 2,
            want_sentence: false,
        }
    }

    #[test]
    fn a_newer_request_cancels_the_in_flight_prediction() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let (calls_tx, calls) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut handlers = Vec::new();
            let mut count = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(error) => panic!("accept: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let calls_tx = calls_tx.clone();
                let delay = if count == 0 { 800 } else { 20 };
                count += 1;
                handlers.push(std::thread::spawn(move || {
                    let mut reader = BufReader::new(&stream);
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    calls_tx
                        .send((Instant::now(), serde_json::from_slice::<serde_json::Value>(&body).unwrap()))
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(delay));
                    let response = serde_json::json!({
                        "id": "test",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "test",
                        "choices": [{
                            "index": 0,
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "{\"words\":[{\"text\":\"开发\",\"pinyin\":\"kai fa\"}],\"sentence\":null}"
                            }
                        }]
                    })
                    .to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response}",
                        response.len()
                    );
                }));
            }
            for handler in handlers {
                handler.join().unwrap();
            }
        });
        let config = PredictConfig {
            base_url: url,
            timeout_ms: 2000,
            ..PredictConfig::default()
        };
        let (requests, request_rx) = tokio::sync::mpsc::unbounded_channel();
        let (response_tx, responses) = mpsc::channel();
        let worker = Worker::new(
            request_rx,
            response_tx,
            ChatClient::new(&config, "test".into()),
            Duration::from_millis(10),
        );
        let worker = std::thread::spawn(move || worker.run().unwrap());

        let mut first = request(1);
        first.letters = "kaifa".into();
        requests.send(first).unwrap();
        let (first_at, _) = calls.recv_timeout(Duration::from_secs(2)).unwrap();

        let mut second = request(2);
        second.letters = "kaifale".into();
        second.pinyin = "kai'fa'le".into();
        requests.send(second).unwrap();
        let (second_at, body) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(second_at.duration_since(first_at) < Duration::from_millis(700));
        assert!(
            body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("kaifale")
        );
        // 第一条请求被取消，它的慢响应不能投递；只收到第二条的结果。
        let response = responses.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(response.sequence, 2);
        drop(requests);
        worker.join().unwrap();
        stopped.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }
}
