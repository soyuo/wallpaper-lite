use crate::IpcError;

/// Run the wallpaper host's named-pipe request loop until the process exits.
pub async fn run() -> Result<(), IpcError> {
    run_on_pipe(&crate::protocol::control_endpoint()).await
}

/// Run the host pipe server with a dedicated playback-command worker.
pub async fn run_with_commands(
    commands: crate::protocol::PlaybackCommandSender,
) -> Result<(), IpcError> {
    run_on_pipe_with_commands(&crate::protocol::control_endpoint(), Some(commands)).await
}

/// Run the control pipe and the independent playback event stream.
pub async fn run_with_commands_and_events(
    commands: crate::protocol::PlaybackCommandSender,
    events: tokio::sync::watch::Receiver<crate::protocol::PlaybackStateEvent>,
) -> Result<(), IpcError> {
    #[cfg(windows)]
    {
        // The control pipe returns Ok only after a Shutdown request; either pipe
        // failing is fatal, so the first one to finish decides the result.
        tokio::select! {
            result = run_on_pipe_with_commands(crate::protocol::PIPE_NAME, Some(commands)) => result,
            result = run_on_event_pipe(crate::protocol::PLAYBACK_EVENTS_PIPE_NAME, events) => result,
        }
    }
    #[cfg(unix)]
    {
        let control = crate::protocol::control_endpoint();
        let playback_events = crate::protocol::events_endpoint();
        tokio::select! {
            result = run_on_pipe_with_commands(&control, Some(commands)) => result,
            result = run_on_event_pipe(&playback_events, events) => result,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (commands, events);
        Err(IpcError::UnsupportedPlatform)
    }
}

#[cfg(any(windows, unix))]
pub(crate) async fn run_on_pipe(pipe_name: &str) -> Result<(), IpcError> {
    run_on_pipe_with_commands(pipe_name, None).await
}

#[cfg(any(windows, unix))]
pub(crate) async fn run_on_pipe_with_commands(
    pipe_name: &str,
    commands: Option<crate::protocol::PlaybackCommandSender>,
) -> Result<(), IpcError> {
    let mut transport = transport::ControlServer::bind(pipe_name)?;
    loop {
        let mut stream = transport.accept().await?;
        let (request_result, shutdown_requested) = serve_request(&mut stream, &commands).await;
        log_request_result(request_result);
        transport.release(stream)?;

        if shutdown_requested {
            tracing::info!(
                component = "ipc",
                event = "shutdown_requested",
                "Host shutdown requested over IPC"
            );
            return Ok(());
        }

        // Each request is isolated; malformed clients and slow readers do not
        // take down the host or prevent the next UI request from connecting.
    }
}

#[cfg(any(windows, unix))]
pub(crate) async fn run_on_event_pipe(
    pipe_name: &str,
    mut events: tokio::sync::watch::Receiver<crate::protocol::PlaybackStateEvent>,
) -> Result<(), IpcError> {
    let mut transport = transport::EventServer::bind(pipe_name)?;
    loop {
        let mut stream = transport.accept().await?;
        if let Err(error) = serve_event_client(&mut stream, &mut events).await {
            tracing::warn!(
                component = "ipc",
                event = "playback_event_client_ended",
                error_code = error.code(),
                diagnostic = %error.diagnostic_summary(),
                "Playback event client connection ended"
            );
        }
        transport.release(stream);
    }
}

/// Read one request from `stream`, run it and write the response.
///
/// Returns the outcome and whether the request asked the host to shut down.
#[cfg(any(windows, unix))]
async fn serve_request<S>(
    stream: &mut S,
    commands: &Option<crate::protocol::PlaybackCommandSender>,
) -> (Result<(), IpcError>, bool)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::{io::AsyncReadExt, time};

    use crate::{
        error::from_io,
        protocol::{
            Command, IO_TIMEOUT, PlaybackCommandErrorCode, Response, ResponseResult,
            decode_request, encode_message, read_frame, write_frame,
        },
    };

    let mut shutdown_requested = false;

    let read_result = time::timeout(IO_TIMEOUT, async {
        let payload = read_frame(&mut *stream).await?;
        decode_request(&payload)
    })
    .await;

    let request_result = match read_result {
        Err(_) => Err(IpcError::Timeout),
        Ok(Err(error)) => Err(error),
        Ok(Ok(request)) => {
            match time::timeout(IO_TIMEOUT, async {
                let request_id = request.request_id;
                let result = match request.command {
                    Command::Ping => ResponseResult::Pong,
                    Command::Shutdown => {
                        shutdown_requested = true;
                        ResponseResult::ShuttingDown
                    }
                    command => match commands {
                        Some(dispatcher) => {
                            let mut trailing_byte = [0_u8; 1];
                            tokio::select! {
                                biased;
                                read = stream.read(&mut trailing_byte) => match read {
                                    Ok(0) => return Err(IpcError::Disconnected),
                                    Ok(_) => return Err(IpcError::MalformedRequest),
                                    Err(error) => return Err(from_io(error)),
                                },
                                result = dispatcher.dispatch(command) => result,
                            }
                        }
                        None => ResponseResult::Error {
                            code: PlaybackCommandErrorCode::PlaybackUnavailable,
                        },
                    },
                };
                let response = encode_message(&Response::new(request_id, result))?;
                write_frame(&mut *stream, &response).await?;

                // Keep the response available until the client has read it and
                // closed its handle. Disconnecting immediately can discard bytes
                // still queued for the client.
                let mut trailing_byte = [0_u8; 1];
                match stream.read(&mut trailing_byte).await {
                    Ok(0) => Ok(()),
                    Ok(_) => Err(IpcError::MalformedRequest),
                    Err(error) => Err(from_io(error)),
                }
            })
            .await
            {
                Ok(result) => result,
                Err(_) => Err(IpcError::Timeout),
            }
        }
    };

    (request_result, shutdown_requested)
}

#[cfg(any(windows, unix))]
fn log_request_result(result: Result<(), IpcError>) {
    match result {
        Ok(()) => tracing::debug!(
            component = "ipc",
            event = "request_completed",
            "IPC request completed"
        ),
        Err(IpcError::Timeout) => tracing::warn!(
            component = "ipc",
            event = "request_timed_out",
            error_code = "timeout",
            "IPC request exceeded its deadline"
        ),
        Err(error) => tracing::warn!(
            component = "ipc",
            event = "request_rejected",
            error_code = error.code(),
            diagnostic = %error.diagnostic_summary(),
            "IPC request failed"
        ),
    }
}

/// Answer a playback-state subscription and stream events until the client leaves.
#[cfg(any(windows, unix))]
async fn serve_event_client<S>(
    stream: &mut S,
    events: &mut tokio::sync::watch::Receiver<crate::protocol::PlaybackStateEvent>,
) -> Result<(), IpcError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::{io::AsyncReadExt, time};

    use crate::{
        error::from_io,
        protocol::{
            Command, IO_TIMEOUT, Response, ResponseResult, decode_request, encode_message,
            read_frame, write_frame,
        },
    };

    let result = time::timeout(IO_TIMEOUT, read_frame(&mut *stream))
        .await
        .map_err(|_| IpcError::Timeout)?;
    let request = decode_request(&result?)?;
    if request.command != Command::SubscribePlaybackState {
        return Err(IpcError::MalformedRequest);
    }

    let request_id = request.request_id;
    let initial = events.borrow_and_update().clone();
    let response = encode_message(&Response::new(
        request_id,
        ResponseResult::PlaybackState(initial),
    ))?;
    time::timeout(IO_TIMEOUT, write_frame(&mut *stream, &response))
        .await
        .map_err(|_| IpcError::Timeout)??;

    let mut trailing_byte = [0_u8; 1];
    loop {
        tokio::select! {
            biased;
            read = stream.read(&mut trailing_byte) => match read {
                Ok(0) => return Ok(()),
                Ok(_) => return Err(IpcError::MalformedRequest),
                Err(error) => return Err(from_io(error)),
            },
            changed = events.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
                let event = events.borrow_and_update().clone();
                let response = encode_message(&Response::new(
                    request_id,
                    ResponseResult::PlaybackState(event),
                ))?;
                time::timeout(IO_TIMEOUT, write_frame(&mut *stream, &response))
                    .await
                    .map_err(|_| IpcError::Timeout)??;
            }
        }
    }
}

#[cfg(windows)]
mod transport {
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    use crate::{IpcError, error::from_io};

    /// One named-pipe instance reused for every control request.
    pub(super) struct ControlServer {
        pipe: Option<NamedPipeServer>,
    }

    impl ControlServer {
        pub(super) fn bind(name: &str) -> Result<Self, IpcError> {
            let mut options = ServerOptions::new();
            options.first_pipe_instance(true).max_instances(1);
            let pipe = options.create(name).map_err(from_io)?;
            Ok(Self { pipe: Some(pipe) })
        }

        pub(super) async fn accept(&mut self) -> Result<NamedPipeServer, IpcError> {
            let pipe = self.pipe.take().expect("pipe is returned by release");
            pipe.connect().await.map_err(from_io)?;
            Ok(pipe)
        }

        pub(super) fn release(&mut self, pipe: NamedPipeServer) -> Result<(), IpcError> {
            pipe.disconnect().map_err(from_io)?;
            self.pipe = Some(pipe);
            Ok(())
        }
    }

    /// Creates a fresh single-instance pipe for each event subscriber.
    pub(super) struct EventServer {
        name: String,
    }

    impl EventServer {
        pub(super) fn bind(name: &str) -> Result<Self, IpcError> {
            Ok(Self {
                name: name.to_owned(),
            })
        }

        pub(super) async fn accept(&mut self) -> Result<NamedPipeServer, IpcError> {
            let pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&self.name)
                .map_err(from_io)?;
            pipe.connect().await.map_err(from_io)?;
            Ok(pipe)
        }

        pub(super) fn release(&mut self, pipe: NamedPipeServer) {
            let _ = pipe.disconnect();
        }
    }
}

#[cfg(unix)]
mod transport {
    use std::{os::unix::fs::PermissionsExt, path::Path};

    use tokio::net::{UnixListener, UnixStream};

    use crate::{IpcError, error::from_io};

    /// Bind a socket that only one host owns.
    ///
    /// A socket file left by a crashed host is removed; one that still accepts
    /// connections belongs to a running host and is never replaced.
    fn bind(path: &str) -> Result<UnixListener, IpcError> {
        if Path::new(path).exists() {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Err(IpcError::Transport(std::io::Error::from(
                    std::io::ErrorKind::AddrInUse,
                )));
            }
            std::fs::remove_file(path).map_err(from_io)?;
        }
        let listener = UnixListener::bind(path).map_err(from_io)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(from_io)?;
        Ok(listener)
    }

    pub(super) struct ControlServer {
        listener: UnixListener,
        path: String,
    }

    impl ControlServer {
        pub(super) fn bind(path: &str) -> Result<Self, IpcError> {
            Ok(Self {
                listener: bind(path)?,
                path: path.to_owned(),
            })
        }

        pub(super) async fn accept(&mut self) -> Result<UnixStream, IpcError> {
            let (stream, _) = self.listener.accept().await.map_err(from_io)?;
            Ok(stream)
        }

        pub(super) fn release(&mut self, stream: UnixStream) -> Result<(), IpcError> {
            drop(stream);
            Ok(())
        }
    }

    impl Drop for ControlServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub(super) struct EventServer {
        listener: UnixListener,
        path: String,
    }

    impl EventServer {
        pub(super) fn bind(path: &str) -> Result<Self, IpcError> {
            Ok(Self {
                listener: bind(path)?,
                path: path.to_owned(),
            })
        }

        pub(super) async fn accept(&mut self) -> Result<UnixStream, IpcError> {
            let (stream, _) = self.listener.accept().await.map_err(from_io)?;
            Ok(stream)
        }

        pub(super) fn release(&mut self, stream: UnixStream) {
            drop(stream);
        }
    }

    impl Drop for EventServer {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) async fn run_on_pipe(_pipe_name: &str) -> Result<(), IpcError> {
    Err(IpcError::UnsupportedPlatform)
}

#[cfg(not(any(windows, unix)))]
pub(crate) async fn run_on_pipe_with_commands(
    _pipe_name: &str,
    _commands: Option<crate::protocol::PlaybackCommandSender>,
) -> Result<(), IpcError> {
    Err(IpcError::UnsupportedPlatform)
}
