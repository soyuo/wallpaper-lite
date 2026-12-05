use std::sync::atomic::{AtomicU64, Ordering};

use crate::{
    IpcError,
    protocol::{Command, ResponseResult},
};

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Send one bounded ping request to the wallpaper host.
pub async fn ping() -> Result<(), IpcError> {
    ping_at(&crate::protocol::control_endpoint()).await
}

/// Send one typed command to the wallpaper host.
pub async fn request(command: Command) -> Result<ResponseResult, IpcError> {
    request_at(&crate::protocol::control_endpoint(), command).await
}

/// Subscribe to coalesced playback-state events from the host.
#[cfg(any(windows, unix))]
pub async fn subscribe_playback_state() -> Result<PlaybackStateSubscription, IpcError> {
    subscribe_playback_state_at(&crate::protocol::events_endpoint()).await
}

#[cfg(any(windows, unix))]
pub struct PlaybackStateSubscription {
    stream: transport::Stream,
    request_id: u64,
}

#[cfg(any(windows, unix))]
impl PlaybackStateSubscription {
    /// Wait for the next current-state event. Dropping the subscription closes
    /// its connection and stops delivery.
    pub async fn next(&mut self) -> Result<crate::protocol::PlaybackStateEvent, IpcError> {
        use tokio::time;

        use crate::protocol::{IO_TIMEOUT, ResponseResult, decode_response, read_frame};

        let payload = time::timeout(IO_TIMEOUT, read_frame(&mut self.stream))
            .await
            .map_err(|_| IpcError::Timeout)??;
        match decode_response(&payload, self.request_id)? {
            ResponseResult::PlaybackState(event) => Ok(event),
            _ => Err(IpcError::MalformedResponse),
        }
    }
}

#[cfg(any(windows, unix))]
async fn subscribe_playback_state_at(
    endpoint: &str,
) -> Result<PlaybackStateSubscription, IpcError> {
    use tokio::time;

    use crate::protocol::{IO_TIMEOUT, Request, encode_message, write_frame};

    let mut stream = transport::connect(endpoint, true).await?;

    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let request = encode_message(&Request::new(request_id, Command::SubscribePlaybackState))?;
    time::timeout(IO_TIMEOUT, write_frame(&mut stream, &request))
        .await
        .map_err(|_| IpcError::Timeout)??;

    Ok(PlaybackStateSubscription { stream, request_id })
}

#[cfg(any(windows, unix))]
pub(crate) async fn ping_at(endpoint: &str) -> Result<(), IpcError> {
    match request_at(endpoint, Command::Ping).await? {
        ResponseResult::Pong => Ok(()),
        _ => Err(IpcError::MalformedResponse),
    }
}

#[cfg(any(windows, unix))]
pub(crate) async fn request_at(
    endpoint: &str,
    command: Command,
) -> Result<ResponseResult, IpcError> {
    use tokio::time;

    use crate::protocol::{
        IO_TIMEOUT, Request, decode_response, encode_message, read_frame, write_frame,
    };

    let mut stream = transport::connect(endpoint, false).await?;
    let request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
    let request = encode_message(&Request::new(request_id, command))?;

    time::timeout(IO_TIMEOUT, async {
        write_frame(&mut stream, &request).await?;
        let response = read_frame(&mut stream).await.map_err(|error| match error {
            IpcError::MalformedMessage => IpcError::MalformedResponse,
            other => other,
        })?;
        decode_response(&response, request_id)
    })
    .await
    .map_err(|_| IpcError::Timeout)?
}

#[cfg(windows)]
mod transport {
    use std::time::Duration;

    use tokio::{
        net::windows::named_pipe::{ClientOptions, NamedPipeClient},
        time::{self, Instant},
    };
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};

    use crate::{IpcError, error::from_io};

    pub(super) type Stream = NamedPipeClient;

    /// Open the pipe, waiting briefly while it is busy. A subscriber also waits
    /// for the pipe to appear, because the event pipe is recreated per client.
    pub(super) async fn connect(
        endpoint: &str,
        wait_for_creation: bool,
    ) -> Result<Stream, IpcError> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(client),
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(code) if code == ERROR_PIPE_BUSY as i32
                            || (wait_for_creation && code == ERROR_FILE_NOT_FOUND as i32)
                    ) && Instant::now() < deadline =>
                {
                    time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    return Err(IpcError::Timeout);
                }
                Err(error) => return Err(from_io(error)),
            }
        }
    }
}

#[cfg(unix)]
mod transport {
    use std::time::Duration;

    use tokio::{
        net::UnixStream,
        time::{self, Instant},
    };

    use crate::{IpcError, error::from_io};

    pub(super) type Stream = UnixStream;

    /// Connect to the host socket. A subscriber also waits for the socket to
    /// appear, matching the Windows event pipe that is recreated per client.
    pub(super) async fn connect(
        endpoint: &str,
        wait_for_creation: bool,
    ) -> Result<Stream, IpcError> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match UnixStream::connect(endpoint).await {
                Ok(stream) => return Ok(stream),
                Err(error)
                    if wait_for_creation
                        && error.kind() == std::io::ErrorKind::NotFound
                        && Instant::now() < deadline =>
                {
                    time::sleep(Duration::from_millis(25)).await;
                }
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    // A stale socket file with no host behind it.
                    return Err(IpcError::HostUnavailable);
                }
                Err(error) => return Err(from_io(error)),
            }
        }
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) async fn ping_at(_endpoint: &str) -> Result<(), IpcError> {
    Err(IpcError::UnsupportedPlatform)
}

#[cfg(not(any(windows, unix)))]
pub(crate) async fn request_at(
    _endpoint: &str,
    _command: Command,
) -> Result<ResponseResult, IpcError> {
    Err(IpcError::UnsupportedPlatform)
}

#[cfg(all(test, windows))]
mod tests {
    use std::{future::Future, time::Duration};

    use tokio::{
        io::AsyncReadExt,
        net::windows::named_pipe::ServerOptions,
        runtime::Builder,
        time::{self, Instant},
    };

    use crate::{
        IpcError,
        protocol::{IO_TIMEOUT, read_frame, write_frame},
    };

    fn test_pipe_name(label: &str) -> String {
        format!(
            r"\\.\pipe\wallpaper-lite-test-{}-{label}",
            std::process::id()
        )
    }

    fn run_test(future: impl Future<Output = ()>) {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create test runtime");
        runtime.block_on(future);
    }

    async fn wait_for_host(pipe_name: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match super::ping_at(pipe_name).await {
                Ok(()) => return,
                Err(IpcError::HostUnavailable) if Instant::now() < deadline => {
                    time::sleep(Duration::from_millis(25)).await;
                }
                result => panic!("expected ping response, got {result:?}"),
            }
        }
    }

    #[test]
    fn host_handles_reconnect_and_releases_pipe_on_shutdown() {
        run_test(async {
            let pipe_name = test_pipe_name("restart");
            let server_name = pipe_name.clone();
            let server =
                tokio::spawn(async move { crate::server::run_on_pipe(&server_name).await });

            wait_for_host(&pipe_name).await;
            super::ping_at(&pipe_name)
                .await
                .expect("reconnect after first ping");

            server.abort();
            let _ = server.await;
            assert!(matches!(
                super::ping_at(&pipe_name).await,
                Err(IpcError::HostUnavailable)
            ));

            let restarted_name = pipe_name.clone();
            let restarted_server =
                tokio::spawn(async move { crate::server::run_on_pipe(&restarted_name).await });
            wait_for_host(&pipe_name).await;
            restarted_server.abort();
            let _ = restarted_server.await;
        });
    }

    #[test]
    fn shutdown_command_is_acknowledged_then_stops_the_server_and_releases_the_pipe() {
        use crate::protocol::{Command, ResponseResult};

        run_test(async {
            let pipe_name = test_pipe_name("shutdown");
            let server_name = pipe_name.clone();
            let server =
                tokio::spawn(async move { crate::server::run_on_pipe(&server_name).await });

            wait_for_host(&pipe_name).await;
            let response = super::request_at(&pipe_name, Command::Shutdown)
                .await
                .expect("shutdown is acknowledged");
            assert_eq!(response, ResponseResult::ShuttingDown);

            let result = time::timeout(Duration::from_secs(3), server)
                .await
                .expect("server stops after shutdown")
                .expect("server task is not cancelled");
            assert!(result.is_ok());
            assert!(matches!(
                super::ping_at(&pipe_name).await,
                Err(IpcError::HostUnavailable)
            ));
        });
    }

    #[test]
    fn playback_commands_round_trip_over_named_pipe_with_typed_state_and_errors() {
        use crate::protocol::{
            Command, IpcPlaybackState, PlaybackCommandErrorCode, PlaybackStateEvent,
            ResponseResult, playback_command_channel,
        };
        use wallpaper_core::playback_settings::{LoopMode, PlaybackSettings};

        run_test(async {
            let pipe_name = test_pipe_name("playback");
            let server_name = pipe_name.clone();
            let (sender, mut receiver) = playback_command_channel();
            let server = tokio::spawn(async move {
                crate::server::run_on_pipe_with_commands(&server_name, Some(sender)).await
            });
            let command_worker = tokio::spawn(async move {
                loop {
                    match receiver.try_recv() {
                        Ok(request) => {
                            let result = match request.command() {
                                Command::SetSpeed { percent } if *percent != 100 => {
                                    ResponseResult::Error {
                                        code: PlaybackCommandErrorCode::UnsupportedSpeed,
                                    }
                                }
                                Command::ApplyPlaybackSettings { source_path, .. }
                                    if source_path == "invalid" =>
                                {
                                    ResponseResult::Error {
                                        code: PlaybackCommandErrorCode::PlaybackSettingsInvalid,
                                    }
                                }
                                Command::ApplyPlaybackSettings { .. } => {
                                    ResponseResult::PlaybackSettingsApplied
                                }
                                _ => ResponseResult::PlaybackState(PlaybackStateEvent {
                                    sequence: 1,
                                    wallpaper_id: Some(7),
                                    state: IpcPlaybackState::Playing,
                                    media_time_100ns: 12_345,
                                    duration_100ns: Some(10_000_000),
                                    frame_rate_numerator: Some(30),
                                    frame_rate_denominator: Some(1),
                                    audio_available: true,
                                    audio_effective_muted: false,
                                    speed_percent: 100,
                                    fps_limit: 60,
                                    loading_video: false,
                                    last_error: None,
                                }),
                            };
                            request.respond(result);
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                            tokio::task::yield_now().await;
                        }
                    }
                }
            });

            wait_for_host(&pipe_name).await;
            for command in [
                Command::LoadVideo {
                    wallpaper_id: 7,
                    path: "C:\\wallpaper\\sample.mp4".into(),
                },
                Command::Play,
                Command::Pause,
                Command::Stop,
                Command::Seek { position_100ns: 0 },
                Command::SetSpeed { percent: 100 },
                Command::SetFps {
                    frames_per_second: 60,
                },
                Command::GetPlaybackState,
            ] {
                let response = super::request_at(&pipe_name, command)
                    .await
                    .expect("playback command response");
                assert!(matches!(
                    response,
                    ResponseResult::PlaybackState(PlaybackStateEvent {
                        state: IpcPlaybackState::Playing,
                        media_time_100ns: 12_345,
                        ..
                    })
                ));
            }
            assert!(matches!(
                super::request_at(&pipe_name, Command::SetSpeed { percent: 33 }).await,
                Ok(ResponseResult::Error {
                    code: PlaybackCommandErrorCode::UnsupportedSpeed
                })
            ));
            let settings = PlaybackSettings::new(7, LoopMode::Full, None, 100, 60, 100, false)
                .expect("valid playback settings");
            assert_eq!(
                super::request_at(
                    &pipe_name,
                    Command::ApplyPlaybackSettings {
                        settings: settings.clone(),
                        source_path: "C:\\wallpaper\\sample.mp4".to_owned(),
                    },
                )
                .await
                .expect("typed settings acknowledgement"),
                ResponseResult::PlaybackSettingsApplied
            );
            assert_eq!(
                super::request_at(
                    &pipe_name,
                    Command::ApplyPlaybackSettings {
                        settings,
                        source_path: "invalid".to_owned(),
                    },
                )
                .await
                .expect("typed settings error response"),
                ResponseResult::Error {
                    code: PlaybackCommandErrorCode::PlaybackSettingsInvalid,
                }
            );

            server.abort();
            let _ = server.await;
            command_worker.abort();
            let _ = command_worker.await;
        });
    }

    #[test]
    fn disconnecting_during_load_video_cancels_the_response_wait() {
        use crate::protocol::{Command, Request, playback_command_channel, write_frame};

        run_test(async {
            let pipe_name = test_pipe_name("load-disconnect");
            let (command_sender, mut command_receiver) = playback_command_channel();
            let server_name = pipe_name.clone();
            let server = tokio::spawn(async move {
                crate::server::run_on_pipe_with_commands(&server_name, Some(command_sender)).await
            });

            wait_for_host(&pipe_name).await;
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut client = loop {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe_name) {
                    Ok(client) => break client,
                    Err(error)
                        if error.raw_os_error() == Some(231) && Instant::now() < deadline =>
                    {
                        time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => panic!("open command pipe: {error}"),
                }
            };
            let payload = crate::protocol::encode_message(&Request::new(
                77,
                Command::LoadVideo {
                    wallpaper_id: 7,
                    path: "C:/wallpaper/slow.mp4".to_owned(),
                },
            ))
            .expect("encode load request");
            write_frame(&mut client, &payload)
                .await
                .expect("write load request");

            let mut request = None;
            while request.is_none() && Instant::now() < deadline {
                request = command_receiver.try_recv().ok();
                if request.is_none() {
                    tokio::task::yield_now().await;
                }
            }
            let request = request.expect("host queued the playback command");
            assert!(!request.response_is_closed());

            drop(client);
            time::timeout(Duration::from_secs(1), async {
                while !request.response_is_closed() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("disconnect cancels command response wait");

            server.abort();
            let _ = server.await;
        });
    }

    #[test]
    fn playback_state_subscription_streams_named_pipe_events() {
        use crate::protocol::{IpcPlaybackState, PlaybackStateEvent};

        run_test(async {
            let pipe_name = test_pipe_name("events");
            let initial = PlaybackStateEvent {
                sequence: 0,
                wallpaper_id: Some(7),
                state: IpcPlaybackState::Stopped,
                media_time_100ns: 0,
                duration_100ns: Some(10_000_000),
                frame_rate_numerator: Some(30),
                frame_rate_denominator: Some(1),
                audio_available: true,
                audio_effective_muted: false,
                speed_percent: 100,
                fps_limit: 60,
                loading_video: false,
                last_error: None,
            };
            let (event_sender, event_receiver) = tokio::sync::watch::channel(initial.clone());
            let server_name = pipe_name.clone();
            let server = tokio::spawn(async move {
                crate::server::run_on_event_pipe(&server_name, event_receiver).await
            });

            let mut subscription = super::subscribe_playback_state_at(&pipe_name)
                .await
                .expect("subscribe to state events");
            assert_eq!(subscription.next().await.expect("initial event"), initial);

            let playing = PlaybackStateEvent {
                sequence: 1,
                state: IpcPlaybackState::Playing,
                media_time_100ns: 250_000,
                ..initial
            };
            event_sender.send_replace(playing.clone());
            assert_eq!(subscription.next().await.expect("playing event"), playing);

            drop(subscription);
            server.abort();
            let _ = server.await;
        });
    }

    #[test]
    fn malformed_response_is_reported_separately_from_unavailable_host() {
        run_test(async {
            let pipe_name = test_pipe_name("malformed");
            assert!(matches!(
                super::ping_at(&pipe_name).await,
                Err(IpcError::HostUnavailable)
            ));

            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)
                .expect("create fake server");
            let fake_server = tokio::spawn(async move {
                server.connect().await.expect("accept client");
                let _ = read_frame(&mut server).await.expect("read request");
                write_frame(&mut server, b"not-json")
                    .await
                    .expect("write malformed response");
                let mut trailing_byte = [0_u8; 1];
                let _ = server.read(&mut trailing_byte).await;
                server.disconnect().expect("disconnect client");
            });

            assert!(matches!(
                super::ping_at(&pipe_name).await,
                Err(IpcError::MalformedResponse)
            ));
            fake_server.await.expect("finish fake server");
        });
    }

    #[test]
    fn response_wait_has_a_deadline() {
        run_test(async {
            let pipe_name = test_pipe_name("timeout");
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)
                .expect("create slow server");
            let fake_server = tokio::spawn(async move {
                server.connect().await.expect("accept client");
                let _ = read_frame(&mut server).await.expect("read request");
                time::sleep(IO_TIMEOUT + Duration::from_secs(1)).await;
                let _ = server.disconnect();
            });

            let result = time::timeout(Duration::from_secs(5), super::ping_at(&pipe_name))
                .await
                .expect("client returns within test guard");
            assert!(matches!(result, Err(IpcError::Timeout)));
            fake_server.abort();
            let _ = fake_server.await;
        });
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use std::{future::Future, time::Duration};

    use tokio::{runtime::Builder, time};

    use crate::{
        IpcError,
        protocol::{Command, IpcPlaybackState, PlaybackStateEvent, ResponseResult},
    };

    fn socket_path(label: &str) -> String {
        std::env::temp_dir()
            .join(format!("wl-{}-{label}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned()
    }

    fn run_test(future: impl Future<Output = ()>) {
        Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create test runtime")
            .block_on(future);
    }

    async fn wait_for_host(path: &str) {
        for _ in 0..120 {
            if super::ping_at(path).await.is_ok() {
                return;
            }
            time::sleep(Duration::from_millis(25)).await;
        }
        panic!("host did not answer");
    }

    #[test]
    fn ping_then_shutdown_stops_the_server_and_removes_the_socket() {
        run_test(async {
            let path = socket_path("shutdown");
            let server_path = path.clone();
            let server =
                tokio::spawn(async move { crate::server::run_on_pipe(&server_path).await });

            wait_for_host(&path).await;
            let response = super::request_at(&path, Command::Shutdown)
                .await
                .expect("shutdown is acknowledged");
            assert_eq!(response, ResponseResult::ShuttingDown);

            let result = time::timeout(Duration::from_secs(3), server)
                .await
                .expect("server stops after shutdown")
                .expect("server task is not cancelled");
            assert!(result.is_ok());
            assert!(!std::path::Path::new(&path).exists());
            assert!(matches!(
                super::ping_at(&path).await,
                Err(IpcError::HostUnavailable)
            ));
        });
    }

    #[test]
    fn second_host_does_not_replace_a_running_one() {
        run_test(async {
            let path = socket_path("duplicate");
            let server_path = path.clone();
            let server =
                tokio::spawn(async move { crate::server::run_on_pipe(&server_path).await });
            wait_for_host(&path).await;

            let second = crate::server::run_on_pipe(&path).await;
            assert!(matches!(second, Err(IpcError::Transport(_))));
            super::ping_at(&path)
                .await
                .expect("first host still answers");

            server.abort();
            let _ = server.await;
        });
    }

    #[test]
    fn stale_socket_file_is_replaced() {
        run_test(async {
            let path = socket_path("stale");
            drop(std::os::unix::net::UnixListener::bind(&path).expect("create stale socket"));
            let server_path = path.clone();
            let server =
                tokio::spawn(async move { crate::server::run_on_pipe(&server_path).await });

            wait_for_host(&path).await;

            server.abort();
            let _ = server.await;
        });
    }

    #[test]
    fn playback_state_events_reach_a_subscriber() {
        run_test(async {
            let path = socket_path("events");
            let event = |sequence| PlaybackStateEvent {
                sequence,
                wallpaper_id: Some(7),
                state: IpcPlaybackState::Playing,
                media_time_100ns: 0,
                duration_100ns: None,
                frame_rate_numerator: None,
                frame_rate_denominator: None,
                audio_available: false,
                audio_effective_muted: false,
                speed_percent: 100,
                fps_limit: 60,
                loading_video: false,
                last_error: None,
            };
            let (sender, receiver) = tokio::sync::watch::channel(event(1));
            let server_path = path.clone();
            let server = tokio::spawn(async move {
                crate::server::run_on_event_pipe(&server_path, receiver).await
            });

            let mut subscription = super::subscribe_playback_state_at(&path)
                .await
                .expect("subscribe");
            assert_eq!(subscription.next().await.expect("initial").sequence, 1);
            sender.send(event(2)).expect("publish");
            assert_eq!(subscription.next().await.expect("update").sequence, 2);

            server.abort();
            let _ = server.await;
        });
    }
}
