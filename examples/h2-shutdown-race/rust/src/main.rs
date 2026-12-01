use std::env;
use std::error::Error;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{timeout, timeout_at, Instant};

type TestError = Box<dyn Error + Send + Sync>;
type Result<T> = std::result::Result<T, TestError>;
type Dispatcher = JoinHandle<Result<()>>;
const CLOSE_LIMIT: Duration = Duration::from_secs(1);
const WORK_LIMIT: Duration = Duration::from_secs(5);
const MESSAGE: &[u8] = b"ping";

#[derive(Clone, Copy, Debug)]
enum Client {
    Old,
    New,
}
#[derive(Clone, Copy, Debug)]
enum Workload {
    Get,
    Drained,
    Connect,
}

// Struct fields drop in declaration order. The receiver observes cancellation
// only after the client-side TcpStream has been dropped.
struct Transport {
    tcp: TcpStream,
    _after_tcp_drop: oneshot::Sender<()>,
}

impl AsyncRead for Transport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

async fn serve(listener: TcpListener) -> Result<()> {
    let (tcp, _) = listener.accept().await?;
    tcp.set_nodelay(true)?;
    let mut conn = h2_server::server::handshake(tcp).await?;
    while let Some(request) = conn.accept().await {
        let (request, mut respond) = request?;
        let mut output = respond.send_response(http1::Response::new(()), false)?;
        if request.method() == http1::Method::CONNECT {
            let mut input = request.into_body();
            tokio::spawn(async move {
                // The client controls the lifetime of the tunnel.
                while let Some(Ok(bytes)) = input.data().await {
                    if input.flow_control().release_capacity(bytes.len()).is_err()
                        || output.send_data(bytes, false).is_err()
                    {
                        return;
                    }
                }
                let _ = output.send_data(Bytes::new(), true);
            });
        } else {
            output.send_data(Bytes::from_static(MESSAGE), true)?;
        }
    }
    Ok(())
}

async fn verify_echo<T: AsyncRead + AsyncWrite + Unpin>(mut tunnel: T) -> Result<()> {
    tunnel.write_all(MESSAGE).await?;
    tunnel.flush().await?;
    let mut data = [0; 4];
    tunnel.read_exact(&mut data).await?;
    verify(&data)
}
fn verify(data: &[u8]) -> Result<()> {
    if data != MESSAGE {
        return Err("peer returned unexpected data".into());
    }
    Ok(())
}

async fn old_client(io: Transport, addr: SocketAddr, workload: Workload) -> Result<Dispatcher> {
    let (mut tx, conn) = hyper_old::client::conn::Builder::new()
        .http2_only(true)
        .handshake::<_, hyper_old::Body>(io)
        .await?;
    let driver = tokio::spawn(async move { Ok(conn.await?) });
    let mut jobs = Vec::new();
    for _ in 0..2 {
        std::future::poll_fn(|cx| tx.poll_ready(cx)).await?;
        match workload {
            Workload::Get | Workload::Drained => {
                let request = hyper_old::Request::get(format!("http://{addr}/"))
                    .body(hyper_old::Body::empty())?;
                let response = tx.send_request(request).await?;
                let body =
                    async move { verify(&hyper_old::body::to_bytes(response.into_body()).await?) };
                if matches!(workload, Workload::Drained) {
                    body.await?;
                } else {
                    jobs.push(tokio::spawn(body));
                }
            }
            Workload::Connect => {
                let request =
                    hyper_old::Request::connect(addr.to_string()).body(hyper_old::Body::empty())?;
                let response = tx.send_request(request).await?;
                let tunnel = hyper_old::upgrade::on(response).await?;
                jobs.push(tokio::spawn(verify_echo(tunnel)));
            }
        }
    }
    drop(tx);
    for job in jobs {
        job.await??;
    }
    Ok(driver)
}

async fn new_client(io: Transport, addr: SocketAddr, workload: Workload) -> Result<Dispatcher> {
    let (mut tx, conn) = hyper_new::client::conn::http2::handshake::<_, _, Empty<Bytes>>(
        TokioExecutor::new(),
        TokioIo::new(io),
    )
    .await?;
    let driver = tokio::spawn(async move { Ok(conn.await?) });
    let mut jobs = Vec::new();
    for _ in 0..2 {
        tx.ready().await?;
        match workload {
            Workload::Get | Workload::Drained => {
                let request =
                    hyper_new::Request::get(format!("http://{addr}/")).body(Empty::new())?;
                let response = tx.send_request(request).await?;
                let body = async move { verify(&response.into_body().collect().await?.to_bytes()) };
                if matches!(workload, Workload::Drained) {
                    body.await?;
                } else {
                    jobs.push(tokio::spawn(body));
                }
            }
            Workload::Connect => {
                let request = hyper_new::Request::connect(addr.to_string()).body(Empty::new())?;
                let response = tx.send_request(request).await?;
                let tunnel = hyper_new::upgrade::on(response).await?;
                jobs.push(tokio::spawn(verify_echo(TokioIo::new(tunnel))));
            }
        }
    }
    drop(tx);
    for job in jobs {
        job.await??;
    }
    Ok(driver)
}

struct Observation {
    tcp_dropped: bool,
    peer_ended: bool,
    dispatch_ended: bool,
}

async fn ended(task: Dispatcher, deadline: Instant) -> Result<bool> {
    match timeout_at(deadline, task).await {
        Err(_) => Ok(false),
        Ok(result) => {
            result??;
            Ok(true)
        }
    }
}

async fn trial(client: Client, workload: Workload) -> Result<Observation> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let addr = listener.local_addr()?;
    let peer = tokio::spawn(serve(listener));
    let (guard, dropped) = oneshot::channel();
    let dispatcher = timeout(WORK_LIMIT, async {
        let tcp = TcpStream::connect(addr).await?;
        tcp.set_nodelay(true)?;
        let transport = Transport {
            tcp,
            _after_tcp_drop: guard,
        };
        match client {
            Client::Old => old_client(transport, addr, workload).await,
            Client::New => new_client(transport, addr, workload).await,
        }
    })
    .await
    .map_err(|_| "workload did not finish before deadline")??;
    let deadline = Instant::now() + CLOSE_LIMIT;
    let (local, remote, dispatch) = tokio::join!(
        timeout_at(deadline, dropped),
        ended(peer, deadline),
        ended(dispatcher, deadline)
    );
    // Sender is never sent a value. Its destructor is the signal we want.
    Ok(Observation {
        tcp_dropped: matches!(local, Ok(Err(_))),
        peer_ended: remote?,
        dispatch_ended: dispatch?,
    })
}

#[derive(Default)]
struct Totals {
    ok: usize,
    local_only: usize,
    peer_only: usize,
    both: usize,
    dispatch_pending: usize,
    errors: usize,
}
impl fmt::Display for Totals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "closed={} local_only_timeout={} peer_only_timeout={} both_timeout={} dispatch_timeouts={} errors={}",
            self.ok,self.local_only,self.peer_only,self.both,self.dispatch_pending,self.errors)
    }
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() > 2 {
        return Err(
            "usage: hyper-close-comparison [trials-per-client] [get|connect|drained]".into(),
        );
    }
    let n: usize = args.first().map(String::as_str).unwrap_or("50").parse()?;
    if n == 0 {
        return Err("trial count must be positive".into());
    }
    let workload = match args.get(1).map(String::as_str).unwrap_or("connect") {
        "get" => Workload::Get,
        "drained" => Workload::Drained,
        "connect" => Workload::Connect,
        _ => return Err("workload must be get, connect, or drained".into()),
    };
    let mut totals = [Totals::default(), Totals::default()];
    let mut rt = runtime()?;
    for round in 0..n {
        for index in [round % 2, 1 - round % 2] {
            let client = [Client::Old, Client::New][index];
            let count = &mut totals[index];
            match rt.block_on(trial(client, workload)) {
                Ok(result) => {
                    match (result.tcp_dropped, result.peer_ended) {
                        (true, true) => count.ok += 1,
                        (false, true) => count.local_only += 1,
                        (true, false) => count.peer_only += 1,
                        (false, false) => count.both += 1,
                    }
                    count.dispatch_pending += usize::from(!result.dispatch_ended);
                    if !result.tcp_dropped || !result.peer_ended || !result.dispatch_ended {
                        eprintln!("trial={} client={client:?} tcp_dropped={} peer_ended={} dispatch_ended={}",
                            round + 1, result.tcp_dropped, result.peer_ended, result.dispatch_ended);
                        // Release even detached tasks before the next sample.
                        rt = runtime()?;
                    }
                }
                Err(e) => {
                    count.errors += 1;
                    rt = runtime()?;
                    eprintln!("trial={} client={client:?} error={e}", round + 1);
                }
            }
        }
    }
    println!(
        "workload={workload:?} trials_per_client={n} workers=4 close_deadline_ms={}",
        CLOSE_LIMIT.as_millis()
    );
    for (label, count) in ["hyper0.14.30/h2-0.3.26", "hyper1.8.1/h2-0.4.13"]
        .iter()
        .zip(&totals)
    {
        println!("{label} {count}");
    }
    if totals.iter().any(|t| t.errors != 0) {
        return Err("workload or protocol errors observed".into());
    }
    Ok(())
}
