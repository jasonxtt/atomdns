use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use atomdns_dns_core::parse_query;
use atomdns_upstream_core::TransportCancellation;
#[cfg(test)]
use tokio::io::AsyncRead;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::assembly::{ForwardCatalog, HostAssembly};
use crate::cache::CacheCatalog;
use crate::config::ListenerKind;
use crate::execution::{
    ExecutionRequest, ExecutionResult, RootEnv, RootRun, SuspendedRoot, SyncStop,
};
use crate::observer::{
    AdmittedQueryGuard, FailureProvenance, LocalFailureKind, QueryObserver, QueryTerminalOutcome,
    QueryTransport, ResponseState, TerminalObservation,
};
use crate::runtime_snapshot::AdmittedSnapshot;
use crate::udp::{drain_tasks, reap_one_task};

const MAX_TCP_FRAME: usize = u16::MAX as usize;
/// Maximum concurrent in-flight pipelined async queries per TCP connection (RFC 7766).
const MAX_TCP_PIPELINE: usize = 64;
/// Maximum synchronous frames drained and coalesced into one `write_all` before yielding.
const SYNC_WRITE_BURST: usize = 32;
/// Initial reusable per-connection read/write buffer size.
const INITIAL_TCP_BUF: usize = 4096;

/// A local TCP listener for the supported W1 DNS-over-TCP path.
pub struct TcpServer {
    /// The upstream and cache owners an unsupervised listener closes when it
    /// stops. A supervised listener holds none: its requests use the admitted
    /// snapshot and the supervisor closes every generation, so holding them
    /// here would keep a replaced generation alive.
    owners: Option<(Arc<ForwardCatalog>, Arc<CacheCatalog>)>,
    listener: Arc<TcpListener>,
    idle_timeout: Duration,
    observer: Arc<QueryObserver>,
    control: crate::runtime_snapshot::RuntimeControl,
    listener_tag: String,
    listener_addr: SocketAddr,
}

impl TcpServer {
    /// Binds a TCP listener after strict configuration compilation.
    pub async fn bind(assembly: &HostAssembly, listen: SocketAddr) -> Result<Self, TcpServerError> {
        Self::bind_listener(assembly, &assembly.config().listener, listen, false).await
    }

    #[cfg(test)]
    async fn bind_with_idle_timeout(
        assembly: &HostAssembly,
        listen: SocketAddr,
        idle_timeout: Duration,
    ) -> Result<Self, TcpServerError> {
        let mut server = Self::bind(assembly, listen).await?;
        server.idle_timeout = idle_timeout;
        Ok(server)
    }

    pub(crate) async fn bind_listener(
        assembly: &HostAssembly,
        declared: &crate::config::ListenerConfig,
        listen: SocketAddr,
        supervised: bool,
    ) -> Result<Self, TcpServerError> {
        Self::bind_listener_with_reuseport(assembly, declared, listen, supervised, false).await
    }

    pub(crate) async fn bind_listener_with_reuseport(
        assembly: &HostAssembly,
        declared: &crate::config::ListenerConfig,
        listen: SocketAddr,
        supervised: bool,
        reuse_port: bool,
    ) -> Result<Self, TcpServerError> {
        if declared.kind != ListenerKind::Tcp {
            return Err(TcpServerError::WrongListener(declared.kind));
        }
        let idle_timeout = assembly
            .config()
            .listeners
            .iter()
            .find(|listener| listener.tag == declared.tag)
            .and_then(|listener| listener.idle_timeout)
            .ok_or(TcpServerError::MissingIdleTimeout)?;
        let listener = crate::bind::tcp_with_reuseport(listen, reuse_port)
            .await
            .map_err(TcpServerError::Bind)?;
        Ok(Self {
            owners: (!supervised).then(|| (assembly.forwards_handle(), assembly.cache_handle())),
            listener: Arc::new(listener),
            idle_timeout,
            observer: assembly.observer_handle(),
            control: assembly.control(),
            listener_tag: declared.tag.clone(),
            listener_addr: declared.listen,
        })
    }

    /// Wraps a pre-bound `std::net::TcpListener` inside a sibling worker's own
    /// Tokio runtime so the listener registers on that worker's epoll reactor.
    pub(crate) fn from_std_listener(
        listener: std::net::TcpListener,
        idle_timeout: Duration,
        control: crate::runtime_snapshot::RuntimeControl,
        observer: Arc<QueryObserver>,
        listener_tag: String,
        listener_addr: SocketAddr,
    ) -> Result<Self, TcpServerError> {
        let listener = TcpListener::from_std(listener).map_err(TcpServerError::Bind)?;
        Ok(Self {
            owners: None,
            listener: Arc::new(listener),
            idle_timeout,
            observer,
            control,
            listener_tag,
            listener_addr,
        })
    }

    pub(crate) async fn bind_snapshot_with_reuseport(
        control: crate::runtime_snapshot::RuntimeControl,
        observer: Arc<QueryObserver>,
        declared: &crate::config::ListenerConfig,
        reuse_port: bool,
    ) -> Result<Self, TcpServerError> {
        let bound = crate::bind::tcp_with_reuseport(declared.listen, reuse_port)
            .await
            .map_err(TcpServerError::Bind)?;
        Ok(Self {
            owners: None,
            listener: Arc::new(bound),
            observer,
            control,
            listener_tag: declared.tag.clone(),
            listener_addr: declared.listen,
            idle_timeout: declared
                .idle_timeout
                .ok_or(TcpServerError::MissingIdleTimeout)?,
        })
    }

    pub(crate) fn binding_key(&self) -> crate::runtime_snapshot::BindingKey {
        (
            self.listener_tag.clone(),
            ListenerKind::Tcp,
            self.listener_addr,
        )
    }

    /// Binds the listener address declared by the compiled W1 YAML.
    pub async fn bind_configured(assembly: &HostAssembly) -> Result<Self, TcpServerError> {
        Self::bind(assembly, assembly.config().listener.listen).await
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TcpServerError> {
        self.listener
            .local_addr()
            .map_err(TcpServerError::LocalAddr)
    }

    /// Accepts connections concurrently and processes each connection's DNS
    /// frames with inline synchronous fast-path and bounded RFC 7766 pipelining.
    /// Shutdown stops admission, cancels and joins every connection task, then
    /// closes the one upstream owner.
    pub async fn serve(self, shutdown: TransportCancellation) -> Result<(), TcpServerError> {
        let mut tasks = JoinSet::new();
        let mut accept_error = None;
        let mut task_error = None;
        let worker_shutdown = shutdown.child_token();

        loop {
            let has_tasks = !tasks.is_empty();
            tokio::select! {
                biased;
                () = worker_shutdown.cancelled() => break,
                joined = reap_one_task(&mut tasks, &mut task_error), if has_tasks => {
                    if joined && task_error.is_some() {
                        shutdown.cancel();
                    }
                }
                accepted = self.listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            let control = self.control.clone();
                            let listener_tag = self.listener_tag.clone();
                            let listener_addr = self.listener_addr;
                            let observer = Arc::clone(&self.observer);
                            let idle_timeout = self.idle_timeout;
                            let connection_shutdown = worker_shutdown.child_token();
                            tasks.spawn_local(async move {
                                process_connection(ConnectionTask {
                                    stream,
                                    control,
                                    listener_tag,
                                    listener_addr,
                                    observer,
                                    // A dual-stack socket reports IPv4 peers as
                                    // IPv4-mapped IPv6.
                                    client_addr: crate::bind::canonical_peer(peer),
                                    idle_timeout,
                                    connection_shutdown,
                                }).await;
                            });
                        }
                        Err(error) => {
                            accept_error = Some(error);
                            shutdown.cancel();
                            break;
                        }
                    }
                }
            }
        }

        shutdown.cancel();
        if let Some((_, cache)) = &self.owners {
            cache.stop_admission();
        }
        drain_tasks(&mut tasks, &mut task_error).await;
        if let Some((forwards, cache)) = &self.owners {
            if let Err(error) = cache.stop_refreshes().await {
                task_error = Some(error.to_string());
            }
            forwards.close_all().await;
        }
        if let Some(error) = task_error {
            return Err(TcpServerError::Task(error));
        }
        if let Some(error) = accept_error {
            return Err(TcpServerError::Accept(error));
        }
        Ok(())
    }
}

struct ConnectionTask {
    stream: TcpStream,
    control: crate::runtime_snapshot::RuntimeControl,
    listener_tag: String,
    listener_addr: SocketAddr,
    observer: Arc<QueryObserver>,
    client_addr: SocketAddr,
    idle_timeout: Duration,
    connection_shutdown: TransportCancellation,
}

enum FrameParse {
    Complete(Range<usize>),
    NeedMore,
    ZeroLength,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActiveDeadline {
    Frame(tokio::time::Instant),
    Idle(tokio::time::Instant),
    None,
}

/// Tracks connection idle timeout separately from whole-frame assembly
/// deadline while preserving RFC 7766 TCP pipelining.
///
/// - When no request is in-flight, waiting for the next frame starts from
///   `idle_deadline`; receiving partial bytes of an incomplete frame keeps that
///   same deadline (matching baseline `timeout(idle_timeout, read_frame)`) and
///   never refreshes it on subsequent partial chunks.
/// - While earlier pipelined requests are in-flight, arriving partial bytes of
///   a subsequent frame arm an independent `frame_deadline = now + timeout`
///   that is likewise never refreshed by partial chunks and stays active even
///   while `has_in_flight` is true.
/// - `idle_deadline` refreshes only on complete-frame progress or completed
///   async responses, never on partial non-frame bytes.
struct TcpDeadlines {
    timeout: Duration,
    idle_deadline: tokio::time::Instant,
    frame_deadline: Option<tokio::time::Instant>,
}

impl TcpDeadlines {
    fn new(now: tokio::time::Instant, timeout: Duration) -> Self {
        Self {
            timeout,
            idle_deadline: now + timeout,
            frame_deadline: None,
        }
    }

    fn on_frames_drained(
        &mut self,
        now: tokio::time::Instant,
        frames_taken: usize,
        has_incomplete_partial: bool,
        pipeline_full: bool,
    ) {
        if frames_taken > 0 {
            self.idle_deadline = now + self.timeout;
            self.frame_deadline = if has_incomplete_partial && !pipeline_full {
                Some(now + self.timeout)
            } else {
                None
            };
        } else if !has_incomplete_partial || pipeline_full {
            self.frame_deadline = None;
        }
    }

    fn on_bytes_read(
        &mut self,
        now: tokio::time::Instant,
        frame_ready: bool,
        has_partial: bool,
        has_in_flight: bool,
    ) {
        if !frame_ready && has_partial && self.frame_deadline.is_none() {
            let deadline = if has_in_flight {
                now + self.timeout
            } else {
                self.idle_deadline.min(now + self.timeout)
            };
            self.frame_deadline = Some(deadline);
        }
    }

    fn on_async_activity(
        &mut self,
        now: tokio::time::Instant,
        has_incomplete_partial: bool,
        can_read: bool,
    ) {
        self.idle_deadline = now + self.timeout;
        if can_read && has_incomplete_partial && self.frame_deadline.is_none() {
            self.frame_deadline = Some(now + self.timeout);
        }
    }

    fn clear_frame(&mut self) {
        self.frame_deadline = None;
    }

    fn active(&self, can_read: bool, has_in_flight: bool) -> ActiveDeadline {
        if can_read {
            if let Some(deadline) = self.frame_deadline {
                return ActiveDeadline::Frame(deadline);
            }
            if !has_in_flight {
                return ActiveDeadline::Idle(self.idle_deadline);
            }
        }
        ActiveDeadline::None
    }
}

#[inline]
fn peek_frame_ready(buf: &[u8], pos: usize) -> bool {
    let avail = buf.len().saturating_sub(pos);
    if avail < 2 {
        return false;
    }
    let len = usize::from(u16::from_be_bytes([buf[pos], buf[pos + 1]]));
    len == 0 || avail >= 2 + len
}

#[inline]
fn take_frame(buf: &[u8], pos: &mut usize) -> FrameParse {
    let avail = buf.len().saturating_sub(*pos);
    if avail < 2 {
        return FrameParse::NeedMore;
    }
    let len = usize::from(u16::from_be_bytes([buf[*pos], buf[*pos + 1]]));
    if len == 0 {
        return FrameParse::ZeroLength;
    }
    if avail < 2 + len {
        return FrameParse::NeedMore;
    }
    let start = *pos + 2;
    let end = start + len;
    *pos = end;
    FrameParse::Complete(start..end)
}

#[inline]
fn compact_read_buf(buf: &mut Vec<u8>, pos: &mut usize) {
    if *pos == 0 {
        return;
    }
    if *pos >= buf.len() {
        buf.clear();
        *pos = 0;
    } else if *pos >= 2048 || buf.len() > 16_384 {
        let remaining = buf.len() - *pos;
        buf.copy_within(*pos.., 0);
        buf.truncate(remaining);
        *pos = 0;
    }
}

async fn read_more(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    pos: &mut usize,
) -> io::Result<usize> {
    compact_read_buf(buf, pos);
    let mut chunk = [0_u8; 4096];
    let n = stream.read(&mut chunk).await?;
    if n > 0 {
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(n)
}

enum SettledTcp {
    Terminal(QueryTerminalOutcome),
    Send(Vec<u8>),
}

fn settle_tcp(mut execution: ExecutionResult, canceled: bool) -> (TerminalObservation, SettledTcp) {
    let response_formed = matches!(&execution.response, ResponseState::Dns { .. });
    let mut response_wire = None;
    let terminal = if canceled {
        Some(QueryTerminalOutcome::Canceled)
    } else if !response_formed {
        Some(QueryTerminalOutcome::NoResponse)
    } else {
        let wire = std::mem::take(&mut execution.response_wire);
        if wire.len() > MAX_TCP_FRAME {
            execution.failure_provenance = Some(FailureProvenance::LocalFailure(
                LocalFailureKind::ResponseConstruction,
            ));
            Some(QueryTerminalOutcome::SendFailed)
        } else {
            response_wire = Some(wire);
            None
        }
    };
    let observation = TerminalObservation {
        outcome: terminal.unwrap_or(QueryTerminalOutcome::NoResponse),
        response: execution.response,
        response_details: execution.response_details,
        cache_status: execution.cache_status,
        final_sequence: execution.final_sequence,
        matched_group: execution.matched_group,
        domain_set: execution.domain_set,
        effective_tag: execution.effective_tag,
        matched_rule_source: execution.matched_rule_source,
        final_upstream: execution.final_upstream,
        upstream_targets: execution.upstream_targets,
        selected_upstream: execution.selected_upstream,
        upstream_attempts: execution.upstream_attempts,
        upstream_diagnostics: execution.upstream_diagnostics,
        failure_provenance: execution.failure_provenance,
        elapsed: Duration::ZERO,
    };
    let settled = match (terminal, response_wire) {
        (None, Some(wire)) => SettledTcp::Send(wire),
        (terminal, _) => SettledTcp::Terminal(terminal.unwrap_or(QueryTerminalOutcome::NoResponse)),
    };
    (observation, settled)
}

#[inline]
fn push_tcp_frame(out: &mut Vec<u8>, wire: &[u8]) {
    out.extend_from_slice(&(wire.len() as u16).to_be_bytes());
    out.extend_from_slice(wire);
}

struct TcpHandedOff {
    suspended: Option<Box<SuspendedRoot>>,
    // Declared before `admission` so any dropped query records its outcome
    // before releasing the snapshot lease.
    admitted: Option<AdmittedQueryGuard>,
    admission: Option<AdmittedSnapshot>,
    raw: Vec<u8>,
    shutdown: TransportCancellation,
}

impl Drop for TcpHandedOff {
    fn drop(&mut self) {
        if let (Some(suspended), Some(admitted), Some(admission)) = (
            self.suspended.take(),
            self.admitted.as_mut(),
            self.admission.as_ref(),
        ) {
            suspended.abandon(&admission.snapshot.config, admitted.execution_checkpoint());
        }
    }
}

struct TcpAsyncResult {
    // Declared before `_admission` so `admitted.finish` runs before snapshot drop.
    admitted: AdmittedQueryGuard,
    settled: SettledTcp,
    _admission: AdmittedSnapshot,
}

async fn continue_tcp_execution(
    suspended: Box<SuspendedRoot>,
    env: &RootEnv<'_, ForwardCatalog>,
    checkpoint: &mut crate::observer::ExecutionCheckpoint,
    request_shutdown: &TransportCancellation,
) -> ExecutionResult {
    let (mut run, dispatch, wait) =
        match (*suspended).resume(env.config, checkpoint, request_shutdown) {
            Ok(resumed) => resumed,
            Err(result) => return result,
        };
    run.drive_from(env, dispatch, wait).await
}

async fn resume_tcp_request(mut handed: TcpHandedOff) -> Option<TcpAsyncResult> {
    let suspended = handed.suspended.take()?;
    let mut admitted = handed.admitted.take()?;
    let admission = handed.admission.take()?;
    let request_shutdown = handed.shutdown.child_token();
    admitted.replace_cancellation(request_shutdown.clone());
    let execution = {
        let snapshot = &admission.snapshot;
        let env = RootEnv {
            config: &snapshot.config,
            cache: &snapshot.cache,
            options: &snapshot.options,
            executor: snapshot.forwards.as_ref(),
            raw: &handed.raw,
            request_shutdown: &request_shutdown,
        };
        continue_tcp_execution(
            suspended,
            &env,
            admitted.execution_checkpoint(),
            &request_shutdown,
        )
        .await
    };
    let (observation, settled) = settle_tcp(execution, request_shutdown.is_cancelled());
    admitted.capture_execution(observation);
    Some(TcpAsyncResult {
        admitted,
        settled,
        _admission: admission,
    })
}

async fn flush_write_buf(
    stream: &mut TcpStream,
    observer: &QueryObserver,
    write_buf: &mut Vec<u8>,
    pending_admitted: &mut Vec<(AdmittedQueryGuard, Option<AdmittedSnapshot>)>,
    cancellation: &TransportCancellation,
) -> bool {
    if write_buf.is_empty() {
        return true;
    }
    if cancellation.is_cancelled() {
        write_buf.clear();
        for (admitted, admission) in pending_admitted.drain(..) {
            admitted.finish(QueryTerminalOutcome::Canceled);
            drop(admission);
        }
        return false;
    }
    // Fast-path synchronous non-blocking write (handles ~99.99% of replies
    // without touching Tokio's async write state machine) while keeping the
    // send->audit commit window linearizable across multi-core workers.
    let send_guard = observer.begin_send_commit();
    let outcome = match stream.try_write(write_buf) {
        Ok(n) if n == write_buf.len() => {
            write_buf.clear();
            for (admitted, admission) in pending_admitted.drain(..) {
                admitted.finish(QueryTerminalOutcome::SendSucceeded);
                drop(admission);
            }
            drop(send_guard);
            return true;
        }
        Ok(n) => {
            drop(send_guard);
            write_response(stream, &write_buf[n..], cancellation).await
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            drop(send_guard);
            write_response(stream, write_buf, cancellation).await
        }
        Err(_) => {
            write_buf.clear();
            for (admitted, admission) in pending_admitted.drain(..) {
                admitted.finish(QueryTerminalOutcome::SendFailed);
                drop(admission);
            }
            drop(send_guard);
            return false;
        }
    };
    write_buf.clear();
    for (admitted, admission) in pending_admitted.drain(..) {
        admitted.finish(outcome);
        drop(admission);
    }
    outcome == QueryTerminalOutcome::SendSucceeded
}

async fn cancel_and_drain(
    shutdown: &TransportCancellation,
    in_flight: &mut JoinSet<Option<TcpAsyncResult>>,
) {
    shutdown.cancel();
    while let Some(joined) = in_flight.join_next().await {
        if let Ok(Some(result)) = joined {
            let outcome = match result.settled {
                SettledTcp::Send(_) => QueryTerminalOutcome::Canceled,
                SettledTcp::Terminal(outcome) => outcome,
            };
            result.admitted.finish(outcome);
            drop(result._admission);
        }
    }
}

fn collect_async_result(
    joined: Result<Option<TcpAsyncResult>, tokio::task::JoinError>,
    write_buf: &mut Vec<u8>,
    pending_admitted: &mut Vec<(AdmittedQueryGuard, Option<AdmittedSnapshot>)>,
    close_after_drain: &mut bool,
) {
    let Ok(Some(result)) = joined else {
        return;
    };
    match result.settled {
        SettledTcp::Send(wire) => {
            push_tcp_frame(write_buf, &wire);
            pending_admitted.push((result.admitted, Some(result._admission)));
        }
        SettledTcp::Terminal(outcome) => {
            result.admitted.finish(outcome);
            drop(result._admission);
            if matches!(
                outcome,
                QueryTerminalOutcome::SendFailed
                    | QueryTerminalOutcome::Canceled
                    | QueryTerminalOutcome::NoResponse
            ) {
                *close_after_drain = true;
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn process_connection(task: ConnectionTask) {
    let ConnectionTask {
        mut stream,
        control,
        listener_tag,
        listener_addr,
        observer,
        client_addr,
        idle_timeout,
        connection_shutdown,
    } = task;
    let mut read_buf = Vec::with_capacity(INITIAL_TCP_BUF);
    let mut read_pos: usize = 0;
    let mut write_buf = Vec::with_capacity(INITIAL_TCP_BUF);
    let mut pending_admitted: Vec<(AdmittedQueryGuard, Option<AdmittedSnapshot>)> =
        Vec::with_capacity(SYNC_WRITE_BURST);
    let mut in_flight: JoinSet<Option<TcpAsyncResult>> = JoinSet::new();
    let mut eof = false;
    let mut close_after_drain = false;
    let mut malformed_zero = false;
    let mut deadlines = TcpDeadlines::new(tokio::time::Instant::now(), idle_timeout);

    loop {
        if !close_after_drain
            && in_flight.len() < MAX_TCP_PIPELINE
            && peek_frame_ready(&read_buf, read_pos)
        {
            let mut handled_sync = 0_usize;
            let mut frames_taken = 0_usize;
            let admitted_batch = control.with_admitted(
                &listener_tag,
                ListenerKind::Tcp,
                listener_addr,
                |snapshot, entry_sequence, enable_audit| {
                    while !close_after_drain
                        && in_flight.len() < MAX_TCP_PIPELINE
                        && handled_sync < SYNC_WRITE_BURST
                    {
                        if connection_shutdown.is_cancelled() {
                            close_after_drain = true;
                            break;
                        }
                        let frame_range = match take_frame(&read_buf, &mut read_pos) {
                            FrameParse::Complete(range) => {
                                frames_taken += 1;
                                range
                            }
                            FrameParse::NeedMore => break,
                            FrameParse::ZeroLength => {
                                malformed_zero = true;
                                close_after_drain = true;
                                break;
                            }
                        };
                        let frame = &read_buf[frame_range];
                        let (header, question) = match parse_query(frame) {
                            Ok(parsed) => parsed,
                            Err(error) => {
                                // A malformed or unsupported DNS message is answered with a
                                // header-only FORMERR/NOTIMP and closes only this connection.
                                observer.record_malformed();
                                if let Some(reply) =
                                    atomdns_dns_core::query_error_reply(frame, error)
                                {
                                    push_tcp_frame(&mut write_buf, &reply);
                                }
                                close_after_drain = true;
                                break;
                            }
                        };
                        let mut admitted = match observer.try_admit_on_listener(
                            enable_audit,
                            client_addr,
                            QueryTransport::Tcp,
                            &question,
                            connection_shutdown.clone(),
                        ) {
                            Ok(admitted) => admitted,
                            Err(error) => {
                                crate::diag::error_line!("native query admission failed: {error}");
                                close_after_drain = true;
                                break;
                            }
                        };
                        let admission_deadline = Instant::now() + snapshot.options.request_deadline;
                        let env = RootEnv {
                            config: &snapshot.config,
                            cache: &snapshot.cache,
                            options: &snapshot.options,
                            executor: snapshot.forwards.as_ref(),
                            raw: frame,
                            request_shutdown: &connection_shutdown,
                        };
                        let request = ExecutionRequest {
                            client: atomdns_sequence_core::ClientContext::from_peer(
                                client_addr.ip(),
                                atomdns_sequence_core::ClientTransport::Tcp,
                            ),
                            config: env.config,
                            cache: env.cache,
                            options: env.options,
                            raw: frame,
                            header,
                            question,
                        };
                        let inline = match RootRun::start_with_overrides(
                            request,
                            Some(entry_sequence),
                            Some(admission_deadline),
                            admitted.execution_checkpoint(),
                            &connection_shutdown,
                        ) {
                            Err(result) => Ok(result),
                            Ok((mut run, step)) => match run.run_sync(&env, step) {
                                SyncStop::Done(result) => Ok(result),
                                SyncStop::Await(dispatch, wait) => Err(run.suspend(dispatch, wait)),
                            },
                        };
                        match inline {
                            Ok(execution) => {
                                let (observation, settled) =
                                    settle_tcp(execution, connection_shutdown.is_cancelled());
                                admitted.capture_execution(observation);
                                match settled {
                                    SettledTcp::Send(wire) => {
                                        push_tcp_frame(&mut write_buf, &wire);
                                        pending_admitted.push((admitted, None));
                                    }
                                    SettledTcp::Terminal(outcome) => {
                                        admitted.finish(outcome);
                                        if matches!(
                                            outcome,
                                            QueryTerminalOutcome::SendFailed
                                                | QueryTerminalOutcome::Canceled
                                                | QueryTerminalOutcome::NoResponse
                                        ) {
                                            close_after_drain = true;
                                            break;
                                        }
                                    }
                                }
                                handled_sync += 1;
                            }
                            Err(suspended) => {
                                let admission = snapshot.admit(entry_sequence, enable_audit);
                                in_flight.spawn_local(resume_tcp_request(TcpHandedOff {
                                    suspended: Some(Box::new(suspended)),
                                    admitted: Some(admitted),
                                    admission: Some(admission),
                                    raw: frame.to_vec(),
                                    shutdown: connection_shutdown.clone(),
                                }));
                            }
                        }
                    }
                },
            );
            compact_read_buf(&mut read_buf, &mut read_pos);
            if admitted_batch.is_none() {
                // DNS admission is closed: drain any in-flight tasks and close.
                cancel_and_drain(&connection_shutdown, &mut in_flight).await;
                return;
            }
            if !flush_write_buf(
                &mut stream,
                &observer,
                &mut write_buf,
                &mut pending_admitted,
                &connection_shutdown,
            )
            .await
            {
                cancel_and_drain(&connection_shutdown, &mut in_flight).await;
                return;
            }
            let has_incomplete_partial =
                read_pos < read_buf.len() && !peek_frame_ready(&read_buf, read_pos);
            if frames_taken > 0 || !has_incomplete_partial {
                deadlines.on_frames_drained(
                    tokio::time::Instant::now(),
                    frames_taken,
                    has_incomplete_partial,
                    in_flight.len() >= MAX_TCP_PIPELINE,
                );
            }
            if handled_sync >= SYNC_WRITE_BURST && peek_frame_ready(&read_buf, read_pos) {
                tokio::task::yield_now().await;
            }
            if !close_after_drain
                && in_flight.len() < MAX_TCP_PIPELINE
                && peek_frame_ready(&read_buf, read_pos)
            {
                continue;
            }
        }

        if (eof || close_after_drain) && in_flight.is_empty() {
            if malformed_zero || (eof && !close_after_drain && read_pos < read_buf.len()) {
                observer.record_malformed();
            }
            return;
        }

        let can_read = !eof && !close_after_drain && in_flight.len() < MAX_TCP_PIPELINE;
        let has_in_flight = !in_flight.is_empty();
        let active_deadline = deadlines.active(can_read, has_in_flight);
        let sleep_deadline = match active_deadline {
            ActiveDeadline::Frame(at) | ActiveDeadline::Idle(at) => Some(at),
            ActiveDeadline::None => None,
        };
        tokio::select! {
            biased;
            () = connection_shutdown.cancelled() => {
                cancel_and_drain(&connection_shutdown, &mut in_flight).await;
                return;
            }
            Some(first) = in_flight.join_next(), if has_in_flight => {
                collect_async_result(
                    first,
                    &mut write_buf,
                    &mut pending_admitted,
                    &mut close_after_drain,
                );
                while let Some(next) = in_flight.try_join_next() {
                    collect_async_result(
                        next,
                        &mut write_buf,
                        &mut pending_admitted,
                        &mut close_after_drain,
                    );
                }
                if !flush_write_buf(
                    &mut stream,
                    &observer,
                    &mut write_buf,
                    &mut pending_admitted,
                    &connection_shutdown,
                )
                .await
                {
                    cancel_and_drain(&connection_shutdown, &mut in_flight).await;
                    return;
                }
                let has_incomplete_partial =
                    read_pos < read_buf.len() && !peek_frame_ready(&read_buf, read_pos);
                let can_read_after =
                    !eof && !close_after_drain && in_flight.len() < MAX_TCP_PIPELINE;
                deadlines.on_async_activity(
                    tokio::time::Instant::now(),
                    has_incomplete_partial,
                    can_read_after,
                );
            }
            read_result = read_more(&mut stream, &mut read_buf, &mut read_pos), if can_read => {
                match read_result {
                    Ok(0) => {
                        eof = true;
                        deadlines.clear_frame();
                    }
                    Ok(_) => {
                        let ready = peek_frame_ready(&read_buf, read_pos);
                        let has_partial = read_pos < read_buf.len();
                        deadlines.on_bytes_read(
                            tokio::time::Instant::now(),
                            ready,
                            has_partial,
                            has_in_flight,
                        );
                    }
                    Err(_) => {
                        if read_pos < read_buf.len() {
                            observer.record_malformed();
                        }
                        cancel_and_drain(&connection_shutdown, &mut in_flight).await;
                        return;
                    }
                }
            }
            () = async {
                if let Some(at) = sleep_deadline {
                    tokio::time::sleep_until(at).await;
                }
            }, if sleep_deadline.is_some() => {
                match active_deadline {
                    ActiveDeadline::Idle(_) => return,
                    ActiveDeadline::Frame(_) => {
                        eof = true;
                        close_after_drain = true;
                        deadlines.clear_frame();
                        if in_flight.is_empty() {
                            return;
                        }
                    }
                    ActiveDeadline::None => unreachable!(),
                }
            }
        }
    }
}

async fn write_response(
    stream: &mut TcpStream,
    response: &[u8],
    cancellation: &TransportCancellation,
) -> QueryTerminalOutcome {
    write_with_control(cancellation, stream.write_all(response)).await
}

async fn write_with_control<F>(
    cancellation: &TransportCancellation,
    write: F,
) -> QueryTerminalOutcome
where
    F: std::future::Future<Output = io::Result<()>>,
{
    tokio::select! {
        biased;
        () = cancellation.cancelled() => QueryTerminalOutcome::Canceled,
        result = write => if result.is_ok() {
            QueryTerminalOutcome::SendSucceeded
        } else {
            QueryTerminalOutcome::SendFailed
        },
    }
}

#[cfg(test)]
async fn read_frame<R>(reader: &mut R) -> io::Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    let mut prefix = [0_u8; 2];
    if read_exact_or_eof(reader, &mut prefix).await? {
        return Ok(None);
    }
    let length = usize::from(u16::from_be_bytes(prefix));
    if length == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "zero-length DNS frame",
        ));
    }
    let mut body = vec![0_u8; length.min(MAX_TCP_FRAME)];
    if read_exact_or_eof(reader, &mut body).await? {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated DNS frame",
        ));
    }
    Ok(Some(body))
}

#[cfg(test)]
async fn read_exact_or_eof<R>(reader: &mut R, buffer: &mut [u8]) -> io::Result<bool>
where
    R: AsyncRead + Unpin,
{
    let mut filled = 0;
    while filled < buffer.len() {
        let read = match reader.read(&mut buffer[filled..]).await {
            Ok(read) => read,
            Err(error) if filled > 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("truncated DNS frame: {error}"),
                ));
            }
            Err(error) => return Err(error),
        };
        if read == 0 {
            if filled == 0 {
                return Ok(true);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated DNS frame",
            ));
        }
        filled += read;
    }
    Ok(false)
}

/// Failures that can occur while owning the TCP listener.
#[derive(Debug)]
pub enum TcpServerError {
    WrongListener(ListenerKind),
    MissingIdleTimeout,
    Bind(io::Error),
    LocalAddr(io::Error),
    Accept(io::Error),
    Task(String),
}

impl fmt::Display for TcpServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongListener(kind) => write!(formatter, "listener is not TCP: {kind:?}"),
            Self::MissingIdleTimeout => write!(formatter, "TCP listener is missing idle timeout"),
            Self::Bind(error) => write!(formatter, "TCP bind failed: {error}"),
            Self::LocalAddr(error) => write!(formatter, "TCP local address failed: {error}"),
            Self::Accept(error) => write!(formatter, "TCP accept failed: {error}"),
            Self::Task(error) => write!(formatter, "TCP connection task failed: {error}"),
        }
    }
}

impl std::error::Error for TcpServerError {}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use atomdns_dns_core::{
        FrameMode, frame_response, parse_query, synthesize_response, validate_response,
    };
    use atomdns_upstream_core::TransportCancellation;
    use tokio::io::AsyncWriteExt;
    use tokio::net::{TcpListener, TcpStream};

    use super::{read_frame, write_with_control};
    use crate::assembly::HostAssembly;
    use crate::assembly::HostRuntime;
    use crate::observer::{
        CacheStatus, QueryTerminalOutcome, QueryTransport, ResponseSource, ResponseState,
    };

    const TCP_CONFIG: &str =
        include_str!("../../../tests/phase5a-baseline/configs/forward-tcp.yaml");

    #[test]
    fn tcp_write_failure_and_pending_write_cancellation_are_distinct() {
        let runtime = HostRuntime::new().expect("test runtime");
        runtime.block_on(async {
            let cancellation = TransportCancellation::new();
            let failure = write_with_control(&cancellation, async {
                Err(std::io::Error::other("injected TCP write failure"))
            })
            .await;
            assert_eq!(failure, QueryTerminalOutcome::SendFailed);

            let cancellation = TransportCancellation::new();
            cancellation.cancel();
            let canceled = write_with_control(&cancellation, std::future::pending()).await;
            assert_eq!(canceled, QueryTerminalOutcome::Canceled);
        });
    }

    #[test]
    fn tcp_connection_records_multiple_queries_and_excludes_partial_input() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").expect("upstream listener");
        upstream
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let upstream_addr = upstream.local_addr().expect("upstream address");
        let yaml = TCP_CONFIG
            .replace("127.0.0.1:15454", &upstream_addr.to_string())
            .replace("enable_audit: false", "enable_audit: true");
        let assembly = HostAssembly::from_yaml(&yaml).expect("native host");

        assembly.block_on(async {
            let upstream = TcpListener::from_std(upstream).expect("Tokio upstream listener");
            let upstream_shutdown = TransportCancellation::new();
            let upstream_stop = upstream_shutdown.clone();
            let upstream_task = tokio::task::spawn_local(async move {
                let mut conns = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        () = upstream_stop.cancelled() => break,
                        accepted = upstream.accept() => {
                            let Ok((mut stream, _)) = accepted else { break; };
                            conns.spawn_local(async move {
                                while let Ok(Some(query)) = read_frame(&mut stream).await {
                                    let (header, question) = parse_query(&query).expect("upstream DNS query");
                                    let response =
                                        synthesize_response(&header, &question, 0).expect("DNS response");
                                    let framed =
                                        frame_response(&response, FrameMode::Stream).expect("framed response");
                                    if stream.write_all(&framed).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                    }
                }
                conns.abort_all();
                while conns.join_next().await.is_some() {}
            });

            let server =
                super::TcpServer::bind(&assembly, "127.0.0.1:0".parse().expect("listen address"))
                    .await
                    .expect("TCP listener");
            let server_addr = server.local_addr().expect("bound listener");
            let shutdown = TransportCancellation::new();
            let server_task = tokio::task::spawn_local(server.serve(shutdown.clone()));
            let mut client = TcpStream::connect(server_addr)
                .await
                .expect("connect client");
            let client_addr: SocketAddr = client.local_addr().expect("client address");
            let first = query(0x4101, "one.example");
            let second = query(0x4102, "two.example");
            let first_frame = frame_response(&first, FrameMode::Stream).expect("first frame");
            let second_frame = frame_response(&second, FrameMode::Stream).expect("second frame");
            client
                .write_all(&[first_frame, second_frame].concat())
                .await
                .expect("write pipelined requests");

            let first_response = read_frame(&mut client)
                .await
                .expect("read first response")
                .expect("first response exists");
            let second_response = read_frame(&mut client)
                .await
                .expect("read second response")
                .expect("second response exists");
            validate_response(&first_response).expect("first DNS response");
            validate_response(&second_response).expect("second DNS response");
            let mut ids = [
                u16::from_be_bytes([first_response[0], first_response[1]]),
                u16::from_be_bytes([second_response[0], second_response[1]]),
            ];
            ids.sort_unstable();
            assert_eq!(ids, [0x4101, 0x4102]);

            while assembly.metrics_snapshot().completed_total != 2 {
                tokio::task::yield_now().await;
            }
            let records = assembly.audit_snapshot().records;
            assert_eq!(records.len(), 2);
            assert!(records.iter().all(|record| record.client_addr == client_addr));
            assert!(records.iter().all(|record| record.transport == QueryTransport::Tcp));
            let mut qnames: Vec<&str> = records.iter().map(|record| record.qname.as_str()).collect();
            qnames.sort_unstable();
            assert_eq!(qnames, vec!["one.example.", "two.example."]);
            assert!(
                records.iter().all(|record| {
                    record.terminal_outcome == QueryTerminalOutcome::SendSucceeded
                        && record.response
                            == ResponseState::Dns {
                                rcode: 0,
                                source: ResponseSource::Upstream("phase5a_forward".into()),
                            }
                        && record.cache_status == CacheStatus::NotApplicable
                        && record.final_sequence.as_deref() == Some("phase5a_entry")
                        && record.final_upstream.as_deref() == Some("phase5a_forward")
                }),
                "unexpected TCP audit records: {records:#?}"
            );

            client
                .write_all(&[0, 10, 1, 2])
                .await
                .expect("partial frame prefix");
            client.shutdown().await.expect("half-close client");
            while assembly.metrics_snapshot().malformed_total != 1 {
                tokio::task::yield_now().await;
            }
            let metrics = assembly.metrics_snapshot();
            assert_eq!(metrics.admitted_total, 2);
            assert_eq!(metrics.completed_total, 2);
            assert_eq!(metrics.in_flight, 0);
            assert_eq!(metrics.send_succeeded_total, 2);
            assert_eq!(metrics.malformed_total, 1);
            assert_eq!(assembly.audit_snapshot().records.len(), 2);

            shutdown.cancel();
            upstream_shutdown.cancel();
            assert!(server_task.await.expect("server task").is_ok());
            upstream_task.await.expect("upstream task");
        });
    }

    #[test]
    fn tcp_pipelining_answers_fast_hit_while_slow_upstream_is_blocked() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").expect("upstream listener");
        upstream
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let upstream_addr = upstream.local_addr().expect("upstream address");
        let yaml = format!(
            r#"log: {{level: error}}
plugins:
  - tag: fast_hosts
    type: hosts
    args:
      entries:
        - "fast.example 192.0.2.7"
  - tag: slow_fwd
    type: forward
    args:
      upstreams:
        - addr: "tcp://{upstream_addr}"
  - tag: main
    type: sequence
    args:
      - exec: $fast_hosts
      - matches: has_resp
        exec: accept
      - exec: $slow_fwd
  - tag: tcp_in
    type: tcp_server
    args: {{entry: main, listen: "127.0.0.1:15454", idle_timeout: 5, enable_audit: true}}
"#
        );
        let assembly = HostAssembly::from_yaml(&yaml).expect("native host");

        assembly.block_on(async {
            let upstream = TcpListener::from_std(upstream).expect("Tokio upstream listener");
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let upstream_task = tokio::task::spawn_local(async move {
                let (mut stream, _) = upstream.accept().await.expect("accept upstream");
                let slow_q = read_frame(&mut stream)
                    .await
                    .expect("read slow")
                    .expect("slow frame");
                let _ = release_rx.await;
                let (header, question) = parse_query(&slow_q).expect("slow query");
                let resp = synthesize_response(&header, &question, 0).expect("slow resp");
                let framed = frame_response(&resp, FrameMode::Stream).expect("framed");
                stream.write_all(&framed).await.expect("write slow");
            });

            let server =
                super::TcpServer::bind(&assembly, "127.0.0.1:0".parse().expect("listen address"))
                    .await
                    .expect("TCP listener");
            let server_addr = server.local_addr().expect("bound listener");
            let shutdown = TransportCancellation::new();
            let server_task = tokio::task::spawn_local(server.serve(shutdown.clone()));

            let mut client = TcpStream::connect(server_addr).await.expect("connect");
            let slow_q = query(0x7001, "slow.example");
            let fast_q = query(0x7002, "fast.example");
            let slow_f = frame_response(&slow_q, FrameMode::Stream).unwrap();
            let fast_f = frame_response(&fast_q, FrameMode::Stream).unwrap();
            // Pipeline slow miss followed immediately by fast local hit.
            client
                .write_all(&[slow_f, fast_f].concat())
                .await
                .expect("write pipelined pair");

            // Fast reply MUST arrive immediately even while slow upstream is blocked!
            let first_reply =
                tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                    .await
                    .expect("fast pipelined reply must not be head-of-line blocked")
                    .expect("read fast reply")
                    .expect("fast reply body");
            assert_eq!(&first_reply[..2], &[0x70, 0x02]);

            // Now release the blocked upstream and receive the slow reply.
            release_tx.send(()).expect("release slow upstream");
            let second_reply =
                tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                    .await
                    .expect("slow pipelined reply timeout")
                    .expect("read slow reply")
                    .expect("slow reply body");
            assert_eq!(&second_reply[..2], &[0x70, 0x01]);

            shutdown.cancel();
            assert!(server_task.await.expect("server task").is_ok());
            upstream_task.await.expect("upstream task");
        });
    }

    #[test]
    fn tcp_deadlines_separate_idle_and_whole_frame_assembly_without_partial_refresh() {
        use super::{ActiveDeadline, TcpDeadlines};

        let t0 = tokio::time::Instant::now();
        let timeout = std::time::Duration::from_secs(5);
        let mut d = TcpDeadlines::new(t0, timeout);

        // 1. Fresh idle connection waits on Idle(t0 + 5s).
        assert_eq!(d.active(true, false), ActiveDeadline::Idle(t0 + timeout));

        // 2. Partial bytes arriving while idle arm Frame deadline capped at the
        //    existing idle_deadline (exact baseline timeout(idle_timeout, read_frame)).
        let t1 = t0 + std::time::Duration::from_secs(2);
        d.on_bytes_read(t1, false, true, false);
        assert_eq!(d.active(true, false), ActiveDeadline::Frame(t0 + timeout));

        // 3. Trickling additional partial bytes MUST NOT refresh frame_deadline.
        let t2 = t0 + std::time::Duration::from_secs(4);
        d.on_bytes_read(t2, false, true, false);
        assert_eq!(d.active(true, false), ActiveDeadline::Frame(t0 + timeout));

        // 4. Completing the frame clears frame_deadline and refreshes idle_deadline.
        let t3 = t0 + std::time::Duration::from_secs(4) + std::time::Duration::from_millis(500);
        d.on_bytes_read(t3, true, true, false);
        d.on_frames_drained(t3, 1, false, false);
        assert_eq!(d.active(true, false), ActiveDeadline::Idle(t3 + timeout));

        // 5. While an earlier pipelined request is in-flight, arriving partial bytes
        //    of a later frame arm Frame(t4 + timeout) and remain active despite
        //    has_in_flight == true.
        let t4 = t3 + std::time::Duration::from_secs(1);
        d.on_bytes_read(t4, false, true, true);
        assert_eq!(d.active(true, true), ActiveDeadline::Frame(t4 + timeout));

        // Further partial chunks while in-flight still do not refresh Frame.
        let t5 = t4 + std::time::Duration::from_secs(3);
        d.on_bytes_read(t5, false, true, true);
        assert_eq!(d.active(true, true), ActiveDeadline::Frame(t4 + timeout));

        // 6. Batch drain with trailing incomplete bytes starts a fresh Frame
        //    deadline for the trailing frame; pipeline-full pauses read deadline
        //    until an in-flight slot frees up.
        let t6 = t5 + std::time::Duration::from_secs(1);
        d.on_frames_drained(t6, 2, true, true);
        assert_eq!(d.active(false, true), ActiveDeadline::None);
        let t7 = t6 + std::time::Duration::from_secs(2);
        d.on_async_activity(t7, true, true);
        assert_eq!(d.active(true, true), ActiveDeadline::Frame(t7 + timeout));

        // 7. Clearing frame deadline while in-flight leaves no idle timer firing.
        d.clear_frame();
        assert_eq!(d.active(true, true), ActiveDeadline::None);
    }

    #[test]
    fn tcp_slowloris_partial_frame_times_out_despite_trickle_bytes() {
        use tokio::io::AsyncReadExt;
        let yaml = r#"
log:
  level: error
plugins:
  - tag: dummy_fwd
    type: forward
    args:
      upstreams:
        - addr: "udp://127.0.0.1:15999"
  - tag: hosts
    type: hosts
    args:
      entries:
        - "full:ok.example 192.0.2.55"
  - tag: main
    type: sequence
    args:
      - exec: $hosts
  - tag: tcp_in
    type: tcp_server
    args: {entry: main, listen: "127.0.0.1:15455", idle_timeout: 1, enable_audit: false}
"#;
        let assembly = HostAssembly::from_yaml(yaml).expect("native host");
        assembly.block_on(async {
            let server = super::TcpServer::bind_with_idle_timeout(
                &assembly,
                "127.0.0.1:0".parse().expect("listen address"),
                std::time::Duration::from_millis(120),
            )
            .await
            .expect("TCP listener");
            let server_addr = server.local_addr().expect("bound listener");
            let shutdown = TransportCancellation::new();
            let server_task = tokio::task::spawn_local(server.serve(shutdown.clone()));

            let mut client = TcpStream::connect(server_addr).await.expect("connect");
            let full = frame_response(&query(0x7101, "ok.example"), FrameMode::Stream).unwrap();
            // Trickle 1 byte every 35 ms (shorter than 120 ms idle_timeout).
            // The whole frame cannot finish within 120 ms, so the server MUST
            // close the connection rather than refreshing the timer per chunk.
            let mut closed = false;
            for byte in full.iter().take(12) {
                if client.write_all(&[*byte]).await.is_err() {
                    closed = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(35)).await;
                let mut probe = [0_u8; 1];
                if let Ok(Ok(0)) = tokio::time::timeout(
                    std::time::Duration::from_millis(5),
                    client.read(&mut probe),
                )
                .await
                {
                    closed = true;
                    break;
                }
            }
            if !closed {
                let mut probe = [0_u8; 1];
                let n = tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    client.read(&mut probe),
                )
                .await
                .expect("slowloris connection must close on whole-frame timeout")
                .unwrap_or(0);
                assert_eq!(n, 0);
            }
            assert_eq!(assembly.metrics_snapshot().malformed_total, 0);

            shutdown.cancel();
            assert!(server_task.await.expect("server task").is_ok());
        });
    }

    #[test]
    fn tcp_partial_frame_timeout_drains_existing_in_flight_pipelined_request() {
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").expect("bind upstream");
        let upstream_addr = upstream.local_addr().expect("upstream addr");
        upstream.set_nonblocking(true).expect("nonblocking");
        let yaml = format!(
            r#"
log:
  level: error
plugins:
  - tag: slow_fwd
    type: forward
    args:
      upstreams:
        - addr: "tcp://{upstream_addr}"
  - tag: main
    type: sequence
    args:
      - exec: $slow_fwd
  - tag: tcp_in
    type: tcp_server
    args: {{entry: main, listen: "127.0.0.1:15456", idle_timeout: 5, enable_audit: false}}
"#
        );
        let assembly = HostAssembly::from_yaml(&yaml).expect("native host");
        assembly.block_on(async {
            let upstream = TcpListener::from_std(upstream).expect("Tokio upstream listener");
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let upstream_task = tokio::task::spawn_local(async move {
                let (mut stream, _) = upstream.accept().await.expect("accept upstream");
                let slow_q = read_frame(&mut stream)
                    .await
                    .expect("read slow")
                    .expect("slow frame");
                let _ = release_rx.await;
                let (header, question) = parse_query(&slow_q).expect("slow query");
                let resp = synthesize_response(&header, &question, 0).expect("slow resp");
                let framed = frame_response(&resp, FrameMode::Stream).expect("framed");
                stream.write_all(&framed).await.expect("write slow");
            });

            let server = super::TcpServer::bind_with_idle_timeout(
                &assembly,
                "127.0.0.1:0".parse().expect("listen address"),
                std::time::Duration::from_millis(120),
            )
            .await
            .expect("TCP listener");
            let server_addr = server.local_addr().expect("bound listener");
            let shutdown = TransportCancellation::new();
            let server_task = tokio::task::spawn_local(server.serve(shutdown.clone()));

            let mut client = TcpStream::connect(server_addr).await.expect("connect");
            let slow_f = frame_response(&query(0x7201, "slow.example"), FrameMode::Stream).unwrap();
            let partial_f = frame_response(&query(0x7202, "part.example"), FrameMode::Stream).unwrap();
            // Send complete frame 1 plus only the first 4 bytes of frame 2.
            let mut combined = slow_f;
            combined.extend_from_slice(&partial_f[..4]);
            client.write_all(&combined).await.expect("write");

            // Wait past the 120 ms whole-frame timeout for frame 2, then release
            // frame 1's upstream: frame 1 MUST still succeed, followed by EOF
            // from the timed-out trailing partial frame.
            tokio::time::sleep(std::time::Duration::from_millis(180)).await;
            release_tx.send(()).expect("release upstream");

            let reply = tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("in-flight reply must still arrive")
                .expect("read reply")
                .expect("reply body");
            assert_eq!(&reply[..2], &[0x72, 0x01]);

            let after = tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("connection must close after draining in-flight request")
                .expect("eof read");
            assert!(after.is_none());

            shutdown.cancel();
            assert!(server_task.await.expect("server task").is_ok());
            upstream_task.await.expect("upstream task");
        });
    }

    #[test]
    fn tcp_segmented_frame_completes_within_deadline() {
        let yaml = r#"
log:
  level: error
plugins:
  - tag: dummy_fwd
    type: forward
    args:
      upstreams:
        - addr: "udp://127.0.0.1:15999"
  - tag: hosts
    type: hosts
    args:
      entries:
        - "full:seg.example 192.0.2.77"
  - tag: main
    type: sequence
    args:
      - exec: $hosts
  - tag: tcp_in
    type: tcp_server
    args: {entry: main, listen: "127.0.0.1:15457", idle_timeout: 5, enable_audit: false}
"#;
        let assembly = HostAssembly::from_yaml(yaml).expect("native host");
        assembly.block_on(async {
            let server = super::TcpServer::bind_with_idle_timeout(
                &assembly,
                "127.0.0.1:0".parse().expect("listen address"),
                std::time::Duration::from_millis(500),
            )
            .await
            .expect("TCP listener");
            let server_addr = server.local_addr().expect("bound listener");
            let shutdown = TransportCancellation::new();
            let server_task = tokio::task::spawn_local(server.serve(shutdown.clone()));

            let mut client = TcpStream::connect(server_addr).await.expect("connect");
            let full = frame_response(&query(0x7301, "seg.example"), FrameMode::Stream).unwrap();
            let split1 = 1; // Split inside the 2-byte length prefix!
            let split2 = full.len() / 2;
            client.write_all(&full[..split1]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            client.write_all(&full[split1..split2]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            client.write_all(&full[split2..]).await.unwrap();

            let reply = tokio::time::timeout(std::time::Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("segmented frame reply")
                .expect("read reply")
                .expect("reply body");
            assert_eq!(&reply[..2], &[0x73, 0x01]);

            shutdown.cancel();
            assert!(server_task.await.expect("server task").is_ok());
        });
    }

    fn query(id: u16, name: &str) -> Vec<u8> {
        let mut query = Vec::from(id.to_be_bytes());
        query.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
        for label in name.split('.') {
            query.push(u8::try_from(label.len()).expect("test label length"));
            query.extend_from_slice(label.as_bytes());
        }
        query.extend_from_slice(&[0, 0, 1, 0, 1]);
        query
    }
}
