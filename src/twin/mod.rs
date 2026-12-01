mod client_observers;
mod consent;
mod factory_reset;
pub mod feature;
mod firmware_update;
#[cfg(test)]
#[path = "mod_test.rs"]
mod mod_test;
mod modem_info;
mod network;
mod offline;
mod provisioning_config;
mod reboot;
mod ssh_tunnel;
mod system_info;
mod wifi_commissioning;

#[cfg(test)]
use {
    mod_test::mod_test::MockMyIotHub as IotHubClient,
    mod_test::mod_test::MyIotHubBuilder as IotHubClientBuilder,
};

#[cfg(not(test))]
use azure_iot_sdk::client::{IotHubClient, IotHubClientBuilder};

use crate::{
    systemd,
    twin::{client_observers::ClientObservers, feature::*},
    web_service,
};
use anyhow::{Context, Result, anyhow, bail};
use azure_iot_sdk::client::*;
use dotenvy;
use futures::{
    future::OptionFuture,
    stream::{SelectAll, pending, select_all},
};
use futures_util::{FutureExt, StreamExt};
use log::{debug, error, info, warn};
use serde_json::json;
use signal_hook::consts::TERM_SIGNALS;
use signal_hook_tokio::Signals;
use std::{
    any::TypeId,
    collections::HashMap,
    env,
    panic::{self, AssertUnwindSafe},
    path::Path,
    time,
};
use tokio::{select, sync::mpsc, task::JoinHandle, time::sleep_until};
use tokio_stream::wrappers::{IntervalStream, ReceiverStream};
use tokio_util::sync::CancellationToken;

const CREATE_CLIENT_RETRY_DELAY: time::Duration = time::Duration::from_secs(10);
const RECONNECT_CLIENT_DELAY: time::Duration = time::Duration::from_secs(1);
const CLIENT_SHUTDOWN_TIMEOUT: time::Duration = time::Duration::from_secs(5);

#[derive(PartialEq)]
enum TwinState {
    Uninitialized,
    Initialized,
    Authenticated,
}

pub struct Twin {
    client: Option<IotHubClient>,
    web_service: Option<web_service::WebService>,
    tx_reported_properties: mpsc::Sender<serde_json::Value>,
    tx_outgoing_message: mpsc::Sender<IotMessage>,
    state: TwinState,
    features: HashMap<TypeId, Box<DynFeature<'static>>>,
    waiting_for_reboot: bool,
    cancel: CancellationToken,
    fs_watcher_handle: Option<JoinHandle<()>>,
    offline: offline::OfflineTracker,
}

impl Twin {
    async fn new(
        tx_command_request: mpsc::Sender<CommandRequest>,
        tx_reported_properties: mpsc::Sender<serde_json::Value>,
        tx_outgoing_message: mpsc::Sender<IotMessage>,
    ) -> Result<Self> {
        let web_service = web_service::WebService::run(tx_command_request.clone()).await?;
        /*
            - init features first
            - start with SystemInfo in order to log useful infos asap
        */
        #[cfg(not(feature = "mock"))]
        let mut fs_watcher = FsWatcher::new()?;
        #[cfg(feature = "mock")]
        let mut fs_watcher = FsWatcher::noop();
        let features = HashMap::from([
            (
                TypeId::of::<system_info::SystemInfo>(),
                DynFeature::new_box(system_info::SystemInfo::new(&mut fs_watcher)?),
            ),
            (
                TypeId::of::<consent::DeviceUpdateConsent>(),
                DynFeature::new_box(consent::DeviceUpdateConsent::new(&mut fs_watcher)?),
            ),
            (
                TypeId::of::<factory_reset::FactoryReset>(),
                DynFeature::new_box(factory_reset::FactoryReset::new(&mut fs_watcher)?),
            ),
            (
                TypeId::of::<firmware_update::FirmwareUpdate>(),
                DynFeature::new_box(firmware_update::FirmwareUpdate::new().await?),
            ),
            (
                TypeId::of::<modem_info::ModemInfo>(),
                DynFeature::new_box(modem_info::ModemInfo::new()),
            ),
            (
                TypeId::of::<network::Network>(),
                DynFeature::new_box(network::Network::default()),
            ),
            (
                TypeId::of::<provisioning_config::ProvisioningConfig>(),
                DynFeature::new_box(provisioning_config::ProvisioningConfig::new()?),
            ),
            (
                TypeId::of::<reboot::Reboot>(),
                DynFeature::new_box(reboot::Reboot::default()),
            ),
            (
                TypeId::of::<ssh_tunnel::SshTunnel>(),
                DynFeature::new_box(ssh_tunnel::SshTunnel::new()),
            ),
            (
                TypeId::of::<wifi_commissioning::WifiCommissioning>(),
                DynFeature::new_box(wifi_commissioning::WifiCommissioning::default()),
            ),
        ]);

        let cancel = CancellationToken::new();
        let fs_watcher_handle = fs_watcher.into_stream(tx_command_request, cancel.child_token())?;

        let twin = Twin {
            client: None,
            web_service,
            tx_reported_properties,
            tx_outgoing_message,
            state: TwinState::Uninitialized,
            features,
            waiting_for_reboot: false,
            offline: offline::OfflineTracker::new(
                time::Instant::now(),
                offline::read_offline_limit(),
                sysinfo::System::uptime()
                    .map(time::Duration::from_secs)
                    // uptime 0 picks the boot deadline, which is never later than the process-start one
                    .unwrap_or_else(|e| {
                        warn!("cannot read the uptime, assume a fresh boot: {e}");
                        time::Duration::ZERO
                    }),
            ),
            cancel,
            fs_watcher_handle,
        };

        twin.connect_web_service().await?;

        Ok(twin)
    }

    fn feature_info(&self) -> serde_json::Value {
        let mut features = serde_json::Map::new();

        // report feature availability and version
        for f in self.features.values() {
            let value = if f.is_enabled() {
                json!({ "version": f.version() })
            } else {
                json!(null)
            };

            features.insert(f.name(), value);
        }

        serde_json::Value::Object(features)
    }

    async fn connect_twin(&mut self) -> Result<()> {
        let client = self.client.as_ref().context("client not present")?;

        // report feature availability and version
        client.twin_report(self.feature_info())?;

        // connect twin channels
        for f in self.features.values_mut() {
            if f.is_enabled() {
                f.connect_twin(
                    self.tx_reported_properties.clone(),
                    self.tx_outgoing_message.clone(),
                )
                .await?;
            }
        }

        Ok(())
    }

    async fn connect_web_service(&self) -> Result<()> {
        web_service::publish(
            web_service::PublishChannel::OnlineStatusV1,
            json!({"iothub": false}),
        )
        .await;

        // connect twin channels
        for f in self.features.values() {
            if f.is_enabled() {
                f.connect_web_service().await?;
            }
        }

        Ok(())
    }

    async fn handle_connection_status(
        &mut self,
        auth_status: AuthenticationStatus,
    ) -> Result<bool> {
        let mut restart_twin = false;
        match auth_status {
            AuthenticationStatus::Authenticated => {
                if self.state != TwinState::Authenticated {
                    info!("Succeeded to connect to iothub");
                    self.offline.connected();

                    self.connect_twin().await?;

                    self.state = TwinState::Authenticated;
                }
            }
            AuthenticationStatus::Unauthenticated(reason) => {
                let was_online = self.state == TwinState::Authenticated;
                if was_online {
                    self.state = TwinState::Initialized;
                }

                match reason {
                    UnauthenticatedReason::BadCredential => {
                        error!(
                            "Failed to connect to iothub: {reason:?}. Possible reasons: certificate renewal, reprovisioning or wrong system time"
                        );

                        /*
                        here we start all over again. reason: there are situations where we get
                        a wrong connection string (BadCredential) from identity service due to wrong system time or
                        certificate renewal caused by iot-identity-service reprovisioning.
                        this may occur on devices without RTC or where time is not synced. since we experienced this
                        behavior only for a moment after boot (e.g. RPI without rtc) we just try again.
                        */

                        restart_twin = true;
                    }
                    // the SDK reconnects by itself after CommunicationError
                    UnauthenticatedReason::CommunicationError
                    | UnauthenticatedReason::RetryExpired
                    | UnauthenticatedReason::ExpiredSasToken
                    | UnauthenticatedReason::NoNetwork
                    | UnauthenticatedReason::Unknown => {
                        info!("Failed to connect to iothub: {reason:?}");
                    }
                    UnauthenticatedReason::DeviceDisabled => {
                        warn!("Failed to connect to iothub: {reason:?}")
                    }
                }

                self.offline
                    .disconnected(time::Instant::now(), reason, was_online);
            }
        }

        let authenticated = auth_status == AuthenticationStatus::Authenticated;

        self.validate_update(authenticated).await?;

        web_service::publish(
            web_service::PublishChannel::OnlineStatusV1,
            json!({"iothub": authenticated}),
        )
        .await;

        Ok(restart_twin)
    }

    async fn handle_request(&mut self, request: CommandRequest) -> Result<()> {
        let cmd = request.command;
        let reply = request.reply;
        let cmd_string = format!("{cmd:?}");

        let feature = self
            .features
            .get_mut(&cmd.feature_id())
            .context("handle_request: failed to get feature mutable")?;

        if !feature.is_enabled() {
            // FsEvents and intervals have no reply channel — drop them for
            // disabled features. Direct methods and web service requests carry a
            // reply channel and must receive the disabled reason; bailing here
            // instead would drop the responder (surfacing to the caller as a
            // generic transport error) and abort the run loop, restarting the
            // whole service over a single request to a suppressed feature.
            let msg = format!("handle_request: feature is disabled {}", feature.name());
            if let Some(reply) = reply {
                // An explicit caller (direct method / web service) is waiting:
                // log at info and deliver the disabled reason.
                info!("{msg}");
                if reply.send(Err(anyhow!("{msg}"))).is_err() {
                    error!("handle_request: {cmd_string} receiver dropped");
                }
            } else {
                // No-reply path (FsEvent/Tick) can fire on every file change or
                // interval; keep it at debug to avoid log spam when a feature is
                // suppressed via `SUPPRESS_*`.
                debug!("{msg}");
            }
            return Ok(());
        }

        info!("handle_request: {}({cmd_string})", feature.name());

        let result = feature.command(&cmd).await;

        match &result {
            Ok(inner_result) => {
                info!("handle_request: {cmd_string} succeeded with result: {inner_result:?}")
            }
            Err(e) => error!("handle_request: {cmd_string} returned error: {e:#}"),
        }

        // also after an error: the env file may be written before a later step fails
        if matches!(cmd, Command::SetWaitOnlineTimeout(_)) {
            self.offline.set_limit(offline::read_offline_limit());
        }

        // a failed command doesn't reboot, so further requests must be handled
        #[cfg(any(test, not(feature = "mock")))]
        if result.is_ok() && cmd.triggers_reboot() {
            self.waiting_for_reboot = true;
        }

        if let Some(reply) = reply
            && reply.send(result).is_err()
        {
            error!("handle_request: {cmd_string} receiver dropped");
        }

        Ok(())
    }

    // Without FsWatcher, feature commands triggered by file changes are lost
    // silently. Surface an error so main exits non-zero and systemd restarts
    // the service with a fresh watcher.
    fn handle_fs_watcher_exit(result: Result<(), tokio::task::JoinError>) -> Result<()> {
        match result {
            Ok(()) => error!("FsWatcher task exited, all file watches are now inactive"),
            Err(e) => error!("FsWatcher task panicked: {e}"),
        }
        bail!("FsWatcher task ended; exiting to let systemd restart the service")
    }

    async fn shutdown(
        &mut self,
        observers: ClientObservers,
        rx_reported_properties: &mut mpsc::Receiver<serde_json::Value>,
        rx_outgoing_message: &mut mpsc::Receiver<IotMessage>,
    ) {
        info!("shutdown");

        self.cancel.cancel();

        drop(observers);

        if let Some(client) = self.client.as_ref() {
            // report remaining properties
            while let Ok(reported) = rx_reported_properties.try_recv() {
                client
                    .twin_report(reported)
                    .unwrap_or_else(|e| error!("couldn't report while shutting down: {e:#}"));
            }

            // send remaining messages
            while let Ok(message) = rx_outgoing_message.try_recv() {
                client
                    .send_d2c_message(message)
                    .unwrap_or_else(|e| error!("couldn't send while shutting down: {e:#}"));
            }
        }

        self.destroy_client().await;

        if let Some(ws) = &self.web_service {
            ws.shutdown().await;
        }
        info!("twin shutdown complete");
    }

    async fn destroy_client(&mut self) {
        if let Some(client) = self.client.as_mut() {
            info!("shutdown iotclient");
            client.shutdown(CLIENT_SHUTDOWN_TIMEOUT).await;
            self.client = None;
        }
    }

    async fn reset_client_with_delay(
        &mut self,
        observers: &mut ClientObservers,
        timeout: Option<time::Duration>,
    ) -> IotHubClientBuilder {
        let (builder, new_observers) = ClientObservers::builder();
        *observers = new_observers;
        self.destroy_client().await;

        if let Some(t) = timeout {
            info!("reset_client: sleep for {}ms", t.as_millis());
            tokio::time::sleep(t).await;
        }

        builder
    }

    fn select_command_requests(
        mut streams: Vec<CommandRequestStream>,
    ) -> SelectAll<CommandRequestStream> {
        // select_next_some() panics once all streams have ended
        streams.push(pending().boxed());
        select_all(streams)
    }

    fn feature_command_request_streams(&mut self) -> Vec<CommandRequestStream> {
        self.features
            .values_mut()
            .filter_map(|f| {
                if !f.is_enabled() {
                    return None;
                }
                match f.command_request_stream(self.cancel.child_token()) {
                    Ok(stream) => stream,
                    // A feature whose stream fails to build is logged and
                    // skipped rather than treated as fatal: setup errors that
                    // must abort the service (e.g. inotify init) are surfaced
                    // earlier via `FsWatcher` in `Twin::new()`. A failure here
                    // means only this one feature produces no events, instead of
                    // taking down the whole run loop.
                    Err(e) => {
                        error!(
                            "feature_command_request_streams: {} failed: {e:#}",
                            f.name()
                        );
                        None
                    }
                }
            })
            .collect()
    }

    async fn validate_update(&mut self, authenticated: bool) -> Result<()> {
        if self.waiting_for_reboot {
            return Ok(());
        }

        self.handle_request(CommandRequest {
            command: Command::ValidateUpdate(authenticated),
            reply: None,
        })
        .await
    }

    pub async fn run() -> Result<()> {
        let (tx_reported_properties, mut rx_reported_properties) = mpsc::channel(100);
        let (tx_outgoing_message, mut rx_outgoing_message) = mpsc::channel(100);
        let (tx_command_request, rx_command_request) = mpsc::channel(100);

        // load env vars from /usr/lib/os-release, e.g. to determine feature availability
        dotenvy::from_path_override(
            Path::new(&env::var("OS_RELEASE_DIR_PATH").unwrap_or("/usr/lib".to_string()))
                .join("os-release"),
        )?;

        let mut twin = Self::new(
            tx_command_request,
            tx_reported_properties,
            tx_outgoing_message,
        )
        .await?;

        let (client_builder, mut observers) = ClientObservers::builder();

        let mut signals = Signals::new(TERM_SIGNALS)?;

        systemd::sd_notify_ready();

        let mut command_requests = twin.feature_command_request_streams();
        command_requests.push(ReceiverStream::new(rx_command_request).boxed());

        let mut fs_watcher_handle = twin.fs_watcher_handle.take();

        tokio::pin! {
            let client_created = Self::connect_iothub_client(client_builder);
            let trigger_watchdog = match systemd::watchdog::WatchdogManager::init().await {
                None => futures_util::stream::empty::<tokio::time::Instant>().boxed(),
                Some(interval) => IntervalStream::new(interval).boxed(),
            };
            let command_requests = Self::select_command_requests(command_requests);
        };

        // `?`, `return` and a panic only leave this block, so every exit runs
        // `shutdown`, which drops the observers before the client is destroyed.
        let result = AssertUnwindSafe(async {
            loop {
                select! (
                    // we enforce top down order to handle select! branches
                    biased;

                    Some(_) = trigger_watchdog.next() => {
                        systemd::watchdog::WatchdogManager::notify().await?;
                    },
                    Some(signal) = signals.next() => {
                        info!("received termination signal: {signal:?}");
                        return Ok(())
                    },
                    Some(result) = OptionFuture::from(fs_watcher_handle.as_mut()) => {
                        return Self::handle_fs_watcher_exit(result);
                    },
                    // before rx_connection_status: the SDK can queue a status of
                    // the new client before the client is returned
                    result = &mut client_created, if twin.client.is_none() => {
                        match result {
                            Ok(client) => {
                                info!("iothub client created");
                                twin.client = Some(client);
                            },
                            Err(e) => {
                                error!("couldn't create iothub client: {e:#}");
                                twin.validate_update(false).await?;
                                let builder = twin.reset_client_with_delay(
                                    &mut observers,
                                    Some(CREATE_CLIENT_RETRY_DELAY),
                                ).await;
                                client_created.set(Self::connect_iothub_client(builder));
                            }
                        }
                    },
                    // a closed observer channel loses all further events of the
                    // client; exit, so that systemd restarts the service
                    status = observers.rx_connection_status.recv() => {
                        let status = status.context("connection status channel closed")?;
                        if twin.handle_connection_status(status).await? {
                            let builder = twin.reset_client_with_delay(
                                &mut observers,
                                Some(RECONNECT_CLIENT_DELAY),
                            ).await;
                            client_created.set(Self::connect_iothub_client(builder));
                        };
                    },
                    // after rx_connection_status: a queued Authenticated comes first
                    Some(()) = OptionFuture::from(
                        twin.offline.deadline().map(|at| sleep_until(at.into()))
                    ) => {
                        if let Some(msg) = twin.offline.expired(time::Instant::now()) {
                            warn!("{msg}");
                        }
                    },
                    // the SDK callback thread blocks until a direct method is answered
                    dm = observers.rx_direct_method.recv(), if !twin.waiting_for_reboot => {
                        let dm = dm.context("direct method channel closed")?;
                        if let Some(request) = direct_method_request(dm) {
                            twin.handle_request(request).await?
                        }
                    },
                    desired = observers.rx_twin_desired.recv(), if !twin.waiting_for_reboot => {
                        let desired = desired.context("desired properties channel closed")?;
                        for request in desired_property_requests(desired) {
                            twin.handle_request(request).await?
                        }
                    },
                    requests = command_requests.select_next_some(), if !twin.waiting_for_reboot => {
                        twin.handle_request(requests).await?
                    },
                    Some(reported) = rx_reported_properties.recv() => {
                        let Some(client) = &twin.client else {
                            error!("couldn't report properties since client not present");
                            continue
                        };

                        client.twin_report(reported)?
                    },
                    Some(message) = rx_outgoing_message.recv() => {
                        let Some(client) = &twin.client else {
                            error!("couldn't send msg since client not present");
                            continue
                        };

                        client.send_d2c_message(message)?
                    },
                );
            }
        })
        .catch_unwind()
        .await;

        twin.shutdown(
            observers,
            &mut rx_reported_properties,
            &mut rx_outgoing_message,
        )
        .await;
        signals.handle().close();
        result.unwrap_or_else(|payload| panic::resume_unwind(payload))
    }

    #[cfg(not(feature = "mock"))]
    async fn connect_iothub_client(builder: IotHubClientBuilder) -> Result<IotHubClient> {
        info!("start client and wait for authentication...");

        builder.build_module_client_from_identity().await
    }

    #[cfg(feature = "mock")]
    async fn connect_iothub_client(builder: IotHubClientBuilder) -> Result<IotHubClient> {
        info!("start client and wait for authentication...");

        builder.build_module_client(
            &env::var("CONNECTION_STRING").context("connection string missing")?,
        )
    }
}
