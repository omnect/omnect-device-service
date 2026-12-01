#[cfg(test)]
#[allow(clippy::module_inception)]
pub mod mod_test {
    use super::super::*;
    use azure_iot_sdk::client::{
        AuthenticationObserver, DirectMethod, DirectMethodObserver, TwinObserver,
    };
    use cp_r::CopyOptions;
    use env_logger::{Builder, Env};
    use futures::FutureExt;
    use futures_executor::block_on;
    use lazy_static::lazy_static;
    use mockall::{automock, predicate::*};
    use rand::{RngExt, distr::Alphanumeric, rng};
    use serde_json::json;
    use std::{
        cell::RefCell,
        env,
        fs::{OpenOptions, copy, create_dir_all, remove_dir_all},
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    lazy_static! {
        static ref LOG: () = if cfg!(debug_assertions) {
            Builder::from_env(Env::default().default_filter_or("debug")).init()
        } else {
            Builder::from_env(Env::default().default_filter_or("info")).init()
        };
    }

    const TMPDIR_FORMAT_STR: &str = "/tmp/omnect-device-service-tests/";
    const UTC_REGEX: &str = r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[\+-]\d{2}:\d{2})";
    const POLL_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    const TEST_CHANNEL_SIZE: usize = 100;

    thread_local! {
        /// Client that the next `build_module_client` on this thread returns,
        /// with the connection status it sends right after it is built.
        static NEXT_CLIENT: RefCell<Option<(MockMyIotHub, AuthenticationStatus)>> =
            const { RefCell::new(None) };
        /// Observer senders of the last built client. The real client also
        /// keeps them until it is destroyed.
        static CLIENT_SENDERS: RefCell<Option<MyIotHubBuilder>> = const { RefCell::new(None) };
    }

    #[derive(Clone, Default)]
    pub struct MyIotHubBuilder {
        tx_connection_status: Option<AuthenticationObserver>,
        tx_twin_desired: Option<TwinObserver>,
        tx_direct_method: Option<DirectMethodObserver>,
    }

    impl MyIotHubBuilder {
        pub fn build_module_client(&self, _connection_string: &str) -> Result<MockMyIotHub> {
            CLIENT_SENDERS.set(Some(self.clone()));
            let Some((client, status)) = NEXT_CLIENT.take() else {
                return Ok(MockMyIotHub::default());
            };
            if let Some(tx) = &self.tx_connection_status {
                tx.try_send(status).expect("send connection status");
            }
            Ok(client)
        }

        pub fn observe_connection_state(
            mut self,
            tx_connection_status: AuthenticationObserver,
        ) -> Self {
            self.tx_connection_status = Some(tx_connection_status);
            self
        }

        pub fn observe_desired_properties(mut self, tx_twin_desired: TwinObserver) -> Self {
            self.tx_twin_desired = Some(tx_twin_desired);
            self
        }

        pub fn observe_direct_methods(mut self, tx_direct_method: DirectMethodObserver) -> Self {
            self.tx_direct_method = Some(tx_direct_method);
            self
        }
    }

    #[allow(dead_code)]
    struct MyIotHub {}

    #[allow(dead_code)]
    #[automock]
    impl MyIotHub {
        pub fn builder() -> MyIotHubBuilder {
            MyIotHubBuilder::default()
        }

        pub fn sdk_version_string() -> String {
            "".to_string()
        }

        pub fn twin_report(&self, _reported: serde_json::Value) -> Result<()> {
            Ok(())
        }

        pub fn send_d2c_message(&self, mut _message: IotMessage) -> Result<()> {
            Ok(())
        }

        pub async fn shutdown(&mut self, _timeout: Duration) {}
    }

    pub struct TestEnvironment {
        dirpath: std::string::String,
    }

    impl TestEnvironment {
        pub fn new(name: &str) -> TestEnvironment {
            lazy_static::initialize(&LOG);
            let dirpath = format!("{}{}", TMPDIR_FORMAT_STR, name);
            create_dir_all(&dirpath).unwrap();
            TestEnvironment { dirpath }
        }

        pub fn copy_directory(&self, dir: &str) -> PathBuf {
            let destdir = String::from(dir);
            let destdir = destdir.split('/').next_back().unwrap();
            let path = PathBuf::from(format!("{}/{}", self.dirpath, destdir));
            CopyOptions::new().copy_tree(dir, &path).unwrap();
            path
        }

        pub fn mkdir(&self, dir: &str) -> PathBuf {
            let destdir = String::from(dir);
            let destdir = destdir.split('/').next_back().unwrap();
            let path = PathBuf::from(format!("{}/{}", self.dirpath, destdir));
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        pub fn copy_file(&self, file: &str) -> PathBuf {
            let destfile = String::from(file);
            let destfile = destfile.split('/').next_back().unwrap();
            let path = PathBuf::from(format!("{}/{}", self.dirpath, destfile));
            copy(file, &path).unwrap();
            path
        }

        pub fn dirpath(&self) -> String {
            self.dirpath.clone()
        }
    }

    impl Drop for TestEnvironment {
        fn drop(&mut self) {
            // place your cleanup code here
            remove_dir_all(&self.dirpath).unwrap_or_else(|e| {
                // ignore all errors if dir cannot be deleted
                error!("cannot remove_dir_all: {e:#}");
            });
        }
    }

    struct TestCase;

    struct TestConfig {
        twin: Twin,
        dir: PathBuf,
    }

    impl TestCase {
        fn run(
            test_files: Vec<&str>,
            test_dirs: Vec<&str>,
            env_vars: Vec<(&str, &str)>,
            set_mock_expectations: impl Fn(&mut MockMyIotHub),
            run_test: impl Fn(&mut TestConfig),
        ) {
            // unique testcase name
            let testcase_name: String = rng()
                .sample_iter(&Alphanumeric)
                .take(10)
                .map(char::from)
                .collect();

            // create unique folder under /tmp/
            let test_env = TestEnvironment::new(testcase_name.as_str());

            // copy test files and dirs
            test_env.copy_file("testfiles/positive/systemd-networkd-wait-online.service");
            test_env.copy_file("testfiles/positive/factory-reset.json");
            test_env.copy_file("testfiles/positive/omnect-os-initramfs-factory-reset.json");
            test_env.copy_file("testfiles/positive/config.toml.est");
            test_env.copy_file("testfiles/positive/deviceid1-bd732105ef89cf8edd2606a5309c8a26b7b5599a4e124a0fe6199b6b2f60e655.cer");
            test_env.copy_file("testfiles/positive/ssh_root_ca.pub");
            test_files.iter().for_each(|file| {
                test_env.copy_file(file);
            });

            test_dirs.iter().for_each(|dir| {
                test_env.copy_directory(dir);
            });

            test_env.mkdir("empty-dir");

            // set env vars
            crate::common::set_env_var("SSH_TUNNEL_DIR_PATH", test_env.dirpath().as_str());
            crate::common::set_env_var("OS_RELEASE_DIR_PATH", test_env.dirpath().as_str());
            crate::common::set_env_var("CONSENT_DIR_PATH", test_env.dirpath().as_str());
            crate::common::set_env_var("WPA_SUPPLICANT_DIR_PATH", test_env.dirpath().as_str());
            crate::common::set_env_var(
                "WAIT_ONLINE_SERVICE_FILE_PATH",
                format!(
                    "{}/systemd-networkd-wait-online.service",
                    test_env.dirpath()
                ),
            );
            crate::common::set_env_var(
                "FACTORY_RESET_CONFIG_FILE_PATH",
                format!("{}/factory-reset.json", test_env.dirpath()),
            );
            crate::common::set_env_var(
                "FACTORY_RESET_RESULT_FILE_PATH",
                format!(
                    "{}/omnect-os-initramfs-factory-reset.json",
                    test_env.dirpath()
                ),
            );
            crate::common::set_env_var(
                "FACTORY_RESET_CUSTOM_CONFIG_DIR_PATH",
                format!("{}/empty-dir", test_env.dirpath()),
            );
            crate::common::set_env_var("CONNECTION_STRING", "my-constr");
            crate::common::set_env_var(
                "IDENTITY_CONFIG_FILE_PATH",
                format!("{}/config.toml.est", test_env.dirpath()),
            );
            crate::common::set_env_var(
                "EST_CERT_FILE_PATH",
                format!(
                    "{}/deviceid1-bd732105ef89cf8edd2606a5309c8a26b7b5599a4e124a0fe6199b6b2f60e655.cer",
                    test_env.dirpath()
                ),
            );
            crate::common::set_env_var(
                "DEVICE_CERT_FILE",
                format!("{}/ssh_root_ca.pub", test_env.dirpath()),
            );
            crate::common::set_env_var(
                "REBOOT_REASON_DIR_PATH",
                "testfiles/positive/reboot_reason",
            );

            env_vars
                .iter()
                .for_each(|env| crate::common::set_env_var(env.0, env.1));

            // create iothub client mock
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let ctx = MockMyIotHub::sdk_version_string_context();
            ctx.expect().returning(|| {
                use azure_iot_sdk::client::IotHubClient as Client;
                Client::sdk_version_string()
            });

            let (tx_reported_properties, mut rx_reported_properties) =
                mpsc::channel(TEST_CHANNEL_SIZE);
            let (tx_outgoing_message, _rx_outgoing_message) = mpsc::channel(TEST_CHANNEL_SIZE);
            let (tx_command_request, _rx_command_request) = mpsc::channel(TEST_CHANNEL_SIZE);

            let mut twin = block_on(Twin::new(
                tx_command_request,
                tx_reported_properties,
                tx_outgoing_message,
            ))
            .unwrap();

            let (client_builder, _observers) = ClientObservers::builder();
            twin.client = Some(
                client_builder
                    .build_module_client("connection_string")
                    .unwrap(),
            );

            // create test config
            let mut config = TestConfig {
                twin,
                dir: PathBuf::from(test_env.dirpath()),
            };

            // set testcase specific mock expectaions
            set_mock_expectations(config.twin.client.as_mut().unwrap());

            // run test
            run_test(&mut config);

            // compute reported properties
            while let Ok(val) = rx_reported_properties.try_recv() {
                info!("{val:?}");
                config
                    .twin
                    .client
                    .as_ref()
                    .unwrap()
                    .twin_report(val)
                    .unwrap()
            }

            // cleanup env vars
            crate::common::remove_env_var("SSH_TUNNEL_DIR_PATH");
            crate::common::remove_env_var("OS_RELEASE_DIR_PATH");
            crate::common::remove_env_var("CONSENT_DIR_PATH");
            crate::common::remove_env_var("WPA_SUPPLICANT_DIR_PATH");
            crate::common::remove_env_var("WAIT_ONLINE_SERVICE_FILE_PATH");
            crate::common::remove_env_var("FACTORY_RESET_CONFIG_FILE_PATH");
            crate::common::remove_env_var("FACTORY_RESET_RESULT_FILE_PATH");
            crate::common::remove_env_var("FACTORY_RESET_CUSTOM_CONFIG_DIR_PATH");
            crate::common::remove_env_var("IDENTITY_CONFIG_FILE_PATH");
            crate::common::remove_env_var("EST_CERT_FILE_PATH");
            env_vars
                .iter()
                .for_each(|e| crate::common::remove_env_var(e.0));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn init_features_ok_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report()
                .with(eq(json!({
                    "device_update_consent": {"version": 1},
                    "factory_reset": {"version": 4},
                    "firmware_update": {"version": 1},
                    "modem_info": null,
                    "network_status": {"version": 3},
                    "provisioning_config": {"version": 1},
                    "reboot": {"version": 2},
                    "ssh_tunnel": {"version": 2},
                    "system_info": {"version": 1},
                    "wifi_commissioning": null,
                })))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                "system_info":{
                    "omnect_device_service_version": env!("CARGO_PKG_VERSION"),
                    "azure_sdk_version": IotHubClient::sdk_version_string(),
                    "boot_time": null,
                    "os": {
                        "name": "OMNECT-gateway-devel",
                        "version": "4.0.17.123456"
                    },
                    "reboot_reason": {
                        "current_boot_id": "56e51a56-f85f-4abd-95bb-fc2335d9b696",
                        "reason": "power-loss"
                    },
                    "hostname": "my-hostname"
                }})))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "ssh_tunnel":{
                        "ca_pub": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKMYssopiqyI+lCGoRCDwE+iBbAqfr1190RcTXzSFYLp tester@TestDevice",
                    }
                })))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "network_status":{
                        "interfaces": [{
                            "ipv4": {
                                "addrs": [{
                                    "addr": "192.168.0.74",
                                    "dhcp": true,
                                    "prefix_len": 24
                                }],
                                "dns": ["192.168.0.1"],
                                "gateways": ["192.168.0.1"]
                            },
                            "mac": "50:2d:f4:35:16:25",
                            "name": "eth0",
                            "file": "/lib/systemd/network/80-wired.network",
                            "online": true
                        },
                        {
                            "ipv4": {
                                "addrs": [],
                                "dns": [],
                                "gateways": []
                            },
                            "mac": "50:2d:f4:2c:0e:51",
                            "name": "eth1",
                            "file": "/lib/systemd/network/80-wired.network",
                            "online": false
                        }]
                    }
                })))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(
                    json!({"wait_online_timeout_secs":{"nanos":0, "secs": 300}}),
                ))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(
                    json!({"device_update_consent":{"general_consent":["swupdate"], "reset_consent_on_fail": false}}),
                ))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({"device_update_consent":{"user_consent_request":[{"swupdate":"<version>"}]}})))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({"device_update_consent":{"user_consent_history":{"swupdate":["<version>"]}}})))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "factory_reset": {
                        "keys": vec!["certificates", "firewall", "network"],
                        "result": {
                            "context": null,
                            "data_wiped": true,
                            "error": null,
                            "paths": ["/etc/omnect/factory-reset.d/"],
                            "status": 0,
                        },
                    }
                })))
                .times(2)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "provisioning_config":{
                        "source": "dps",
                        "method": {
                            "x509": {
                                "expires": "2024-10-10T11:27:38Z",
                                "est": true,
                            }
                        }
                    }
                })))
                .times(2)
                .returning(|_| Ok(()));
        };

        let test = |test_attr: &'_ mut TestConfig| {
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());
        };

        TestCase::run(test_files, vec![], vec![], expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn init_features_no_factory_reset_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];
        let env_vars = vec![("SUPPRESS_FACTORY_RESET", "true")];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report()
                .with(eq(json!({
                    "device_update_consent": {"version": 1},
                    "factory_reset": null,
                    "firmware_update": {"version": 1},
                    "modem_info": null,
                    "network_status": {"version": 3},
                    "provisioning_config": {"version": 1},
                    "reboot": {"version": 2},
                    "ssh_tunnel": {"version": 2},
                    "system_info": {"version": 1},
                    "wifi_commissioning": null,
                })))
                .times(1)
                .returning(|_| Ok(()));

            let s = IotHubClient::sdk_version_string();
            mock.expect_twin_report()
                .with(eq(json!({"system_info":{
                    "omnect_device_service_version": env!("CARGO_PKG_VERSION"),
                    "azure_sdk_version": s,
                    "boot_time": null,
                    "os": {
                        "name": "OMNECT-gateway-devel",
                        "version": "4.0.17.123456"
                    },
                    "reboot_reason": {
                        "current_boot_id": "56e51a56-f85f-4abd-95bb-fc2335d9b696",
                        "reason": "power-loss"
                    },
                    "hostname": "my-hostname"
                }})))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "ssh_tunnel":{
                        "ca_pub": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKMYssopiqyI+lCGoRCDwE+iBbAqfr1190RcTXzSFYLp tester@TestDevice",
                    }
                })))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "network_status":{
                        "interfaces": [{
                            "ipv4": {
                                "addrs": [{
                                    "addr": "192.168.0.74",
                                    "dhcp": true,
                                    "prefix_len": 24
                                }],
                                "dns": ["192.168.0.1"],
                                "gateways": ["192.168.0.1"]
                            },
                            "mac": "50:2d:f4:35:16:25",
                            "name": "eth0",
                            "file": "/lib/systemd/network/80-wired.network",
                            "online": true
                        },
                        {
                            "ipv4": {
                                "addrs": [],
                                "dns": [],
                                "gateways": []
                            },
                            "mac": "50:2d:f4:2c:0e:51",
                            "name": "eth1",
                            "file": "/lib/systemd/network/80-wired.network",
                            "online": false
                        }]
                    }
                })))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(
                    json!({"wait_online_timeout_secs":{"nanos":0, "secs": 300}}),
                ))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(
                    json!({"device_update_consent":{"general_consent":["swupdate"], "reset_consent_on_fail": false}}),
                ))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({"device_update_consent":{"user_consent_request":[{"swupdate":"<version>"}]}})))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({"device_update_consent":{"user_consent_history":{"swupdate":["<version>"]}}})))
                .times(1)
                .returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "provisioning_config":{
                        "source": "dps",
                        "method": {
                            "x509": {
                                "expires": "2024-10-10T11:27:38Z",
                                "est": true,
                            }
                        }
                    }
                })))
                .times(1)
                .returning(|_| Ok(()));
        };

        let test = |test_attr: &'_ mut TestConfig| {
            assert!(
                !test_attr
                    .twin
                    .features
                    .get_mut(&TypeId::of::<factory_reset::FactoryReset>())
                    .unwrap()
                    .is_enabled()
            );
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());
        };

        TestCase::run(test_files, vec![], env_vars, expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disabled_feature_drops_fs_event_silently_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];
        let env_vars = vec![("SUPPRESS_FACTORY_RESET", "true")];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());

            // FsEvent targeting a disabled feature (no reply channel) should be dropped silently
            let result = block_on(async {
                test_attr
                    .twin
                    .handle_request(CommandRequest {
                        command: Command::FsEvent(FsEventCommand {
                            kind: feature::FsEventKind::DirModified,
                            feature_id: TypeId::of::<factory_reset::FactoryReset>(),
                            path: PathBuf::from("/unused"),
                        }),
                        reply: None,
                    })
                    .await
            });
            assert!(result.is_ok(), "FsEvent for disabled feature should be Ok");

            // Direct method targeting a disabled feature carries a reply channel.
            // handle_request must stay Ok (the run loop survives) and deliver the
            // "feature is disabled" error to the caller via that channel — not
            // drop the responder, which would surface as a generic transport error.
            let (tx, rx) = tokio::sync::oneshot::channel();
            let result = block_on(async {
                test_attr
                    .twin
                    .handle_request(CommandRequest {
                        command: Command::FactoryReset(factory_reset::FactoryResetCommand {
                            mode: factory_reset::FactoryResetMode::Mode1,
                            preserve: vec![],
                        }),
                        reply: Some(tx),
                    })
                    .await
            });
            assert!(
                result.is_ok(),
                "handle_request must not abort the run loop for a disabled feature"
            );
            let reply = block_on(rx).expect("reply channel must not be dropped");
            let err = reply.expect_err("disabled feature must return an error to the caller");
            assert!(
                format!("{err:#}").contains("feature is disabled"),
                "caller must receive the disabled reason, got: {err:#}"
            );
        };

        TestCase::run(test_files, vec![], env_vars, expect, test);
    }

    #[test]
    fn fs_watcher_exit_bails_test() {
        // Ok(()) path: FsWatcher task exited cleanly — still treated as fatal.
        let err = Twin::handle_fs_watcher_exit(Ok(()))
            .expect_err("handle_fs_watcher_exit must return Err");

        assert!(
            err.to_string().contains("FsWatcher task ended"),
            "unexpected error message: {err:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fs_watcher_exit_on_panic_bails_test() {
        // Companion to the Ok(()) test above: a panicked FsWatcher task yields
        // a real `JoinError`. Both paths must bail with the same restart
        // message so the systemd unit treats them identically.
        // `JoinError` has no public constructor — obtain a real one by
        // awaiting a deliberately panicking task.
        let join_err = tokio::spawn(async {
            panic!("intentional panic for test");
        })
        .await
        .expect_err("spawned task should panic");

        let err = Twin::handle_fs_watcher_exit(Err(join_err))
            .expect_err("handle_fs_watcher_exit must return Err on panic");

        assert!(
            err.to_string().contains("FsWatcher task ended"),
            "unexpected error message on panic path: {err:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_destroys_client_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
            mock.expect_shutdown().times(1).returning(|_| ());
        };

        let test = |test_attr: &mut TestConfig| {
            let (_tx_rep, mut rx_rep) = mpsc::channel(TEST_CHANNEL_SIZE);
            let (_tx_out, mut rx_out) = mpsc::channel(TEST_CHANNEL_SIZE);

            block_on(test_attr.twin.shutdown(
                ClientObservers::channels().1,
                &mut rx_rep,
                &mut rx_out,
            ));

            assert!(
                test_attr.twin.client.is_none(),
                "shutdown must drop the iot hub client"
            );
        };

        TestCase::run(test_files, vec![], vec![], expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_drops_observers_before_reporting_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |test_attr: &mut TestConfig| {
            let (senders, observers) = ClientObservers::channels();
            let dropped_before_report = Arc::new(AtomicBool::new(false));
            let dropped_in_mock = Arc::clone(&dropped_before_report);

            let client = test_attr.twin.client.as_mut().expect("client present");
            client.expect_twin_report().times(1).returning(move |_| {
                dropped_in_mock.store(senders.tx_connection_status.is_closed(), Ordering::SeqCst);
                Ok(())
            });
            client.expect_shutdown().times(1).returning(|_| ());

            let (tx_rep, mut rx_rep) = mpsc::channel(TEST_CHANNEL_SIZE);
            let (_tx_out, mut rx_out) = mpsc::channel(TEST_CHANNEL_SIZE);
            tx_rep
                .try_send(json!({}))
                .expect("queue reported properties");

            block_on(test_attr.twin.shutdown(observers, &mut rx_rep, &mut rx_out));
            test_attr.twin.client = Some(MockMyIotHub::default());

            assert!(
                dropped_before_report.load(Ordering::SeqCst),
                "shutdown must drop the observers before it reports"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_destroys_client_on_error_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |_: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let mut client = MockMyIotHub::default();
            client
                .expect_twin_report()
                .returning(|_| Err(anyhow!("twin report failed")));
            client.expect_shutdown().times(1).returning(|_| ());
            // `connect_twin` on Authenticated fails, which ends the run loop with an error
            NEXT_CLIENT.set(Some((client, AuthenticationStatus::Authenticated)));

            let err = block_on(Twin::run()).expect_err("run must return the error");

            assert!(
                err.to_string().contains("twin report failed"),
                "unexpected error: {err:#}"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_shuts_down_client_on_panic_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |_: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let mut client = MockMyIotHub::default();
            client
                .expect_twin_report()
                .returning(|_| panic!("twin report panicked"));
            // mockall skips its call count checks while a thread panics
            let shut_down = Arc::new(AtomicBool::new(false));
            let shut_down_in_mock = Arc::clone(&shut_down);
            client
                .expect_shutdown()
                .times(1)
                .returning(move |_| shut_down_in_mock.store(true, Ordering::SeqCst));
            // `connect_twin` on Authenticated panics inside the run loop
            NEXT_CLIENT.set(Some((client, AuthenticationStatus::Authenticated)));

            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(Twin::run())));

            assert!(result.is_err(), "run must pass the panic on");
            assert!(
                shut_down.load(Ordering::SeqCst),
                "run must shut down the client on a panic"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    /// `connect_twin` on Authenticated reports, and in that report the client
    /// drops the senders that `close` removes.
    fn run_exits_on_closed_observer_channel(
        close: fn(&mut MyIotHubBuilder),
        expected_error: &'static str,
    ) {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let test = move |_: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let mut client = MockMyIotHub::default();
            client.expect_twin_report().returning(move |_| {
                CLIENT_SENDERS.with_borrow_mut(|senders| {
                    if let Some(senders) = senders {
                        close(senders);
                    }
                });
                Ok(())
            });
            client.expect_shutdown().times(1).returning(|_| ());
            NEXT_CLIENT.set(Some((client, AuthenticationStatus::Authenticated)));

            let err = block_on(Twin::run()).expect_err("run must return an error");

            assert!(
                err.to_string().contains(expected_error),
                "unexpected error: {err:#}"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_exits_on_closed_connection_status_channel_test() {
        run_exits_on_closed_observer_channel(
            |senders| senders.tx_connection_status = None,
            "connection status channel closed",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_exits_on_closed_direct_method_channel_test() {
        run_exits_on_closed_observer_channel(
            |senders| senders.tx_direct_method = None,
            "direct method channel closed",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_exits_on_closed_desired_properties_channel_test() {
        run_exits_on_closed_observer_channel(
            |senders| senders.tx_twin_desired = None,
            "desired properties channel closed",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_continues_after_client_reset_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |_: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(2).returning(MyIotHubBuilder::default);

            let mut new_client = MockMyIotHub::default();
            new_client
                .expect_twin_report()
                .returning(|_| Err(anyhow!("report of new client failed")));
            new_client.expect_shutdown().times(1).returning(|_| ());
            let mut new_client = Some(new_client);

            // BadCredential resets the client
            let mut old_client = MockMyIotHub::default();
            old_client.expect_twin_report().returning(|_| Ok(()));
            old_client.expect_shutdown().times(1).returning(move |_| {
                // the real client drops its senders when it is destroyed
                CLIENT_SENDERS.take();
                NEXT_CLIENT.set(
                    new_client
                        .take()
                        .map(|client| (client, AuthenticationStatus::Authenticated)),
                );
            });
            NEXT_CLIENT.set(Some((
                old_client,
                AuthenticationStatus::Unauthenticated(UnauthenticatedReason::BadCredential),
            )));

            let err = block_on(Twin::run()).expect_err("run must return an error");

            assert!(
                err.to_string().contains("report of new client failed"),
                "run must go on with the new client after a reset, but failed with: {err:#}"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reset_client_drops_observers_before_destroy_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |test_attr: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let (senders, mut observers) = ClientObservers::channels();
            let dropped_before_destroy = Arc::new(AtomicBool::new(false));
            let dropped_in_mock = Arc::clone(&dropped_before_destroy);

            test_attr
                .twin
                .client
                .as_mut()
                .expect("client present")
                .expect_shutdown()
                .times(1)
                .returning(move |_| {
                    dropped_in_mock
                        .store(senders.tx_connection_status.is_closed(), Ordering::SeqCst);
                });

            let _builder = block_on(test_attr.twin.reset_client_with_delay(&mut observers, None));

            let client_dropped = test_attr.twin.client.is_none();
            test_attr.twin.client = Some(MockMyIotHub::default());

            assert!(client_dropped, "reset must drop the iot hub client");
            assert!(
                dropped_before_destroy.load(Ordering::SeqCst),
                "reset must drop the old observers before the client is destroyed"
            );
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reset_client_unblocks_direct_method_of_old_client_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |test_attr: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let (senders, mut observers) = ClientObservers::channels();
            let (responder, rx_result) = tokio::sync::oneshot::channel();
            senders
                .tx_direct_method
                .try_send(DirectMethod {
                    name: "reboot".to_string(),
                    payload: json!({}),
                    responder,
                })
                .expect("send direct method");

            // a direct method callback of the SDK blocks its thread until it gets a reply
            let callback = std::thread::spawn(move || rx_result.blocking_recv());

            // the SDK joins the callback thread when the client is destroyed
            let mut callback = Some(callback);
            test_attr
                .twin
                .client
                .as_mut()
                .expect("client present")
                .expect_shutdown()
                .times(1)
                .returning(move |_| {
                    let callback = callback.take().expect("callback thread");
                    let start = std::time::Instant::now();
                    while !callback.is_finished() {
                        assert!(
                            start.elapsed() < POLL_TIMEOUT,
                            "direct method of the old client is still blocked"
                        );
                        std::thread::sleep(POLL_INTERVAL);
                    }
                    let reply = callback.join().expect("callback thread panicked");
                    assert!(
                        reply.is_err(),
                        "direct method of the old client must get no reply"
                    );
                });

            let _builder = block_on(test_attr.twin.reset_client_with_delay(&mut observers, None));

            test_attr.twin.client = Some(MockMyIotHub::default());
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn connection_status_validates_update_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |test_attr: &mut TestConfig| {
            // without the feature that handles ValidateUpdate, handling it fails
            test_attr
                .twin
                .features
                .remove(&Command::ValidateUpdate(true).feature_id());

            let status =
                AuthenticationStatus::Unauthenticated(UnauthenticatedReason::CommunicationError);

            let err = block_on(test_attr.twin.handle_connection_status(status))
                .expect_err("connection status must handle ValidateUpdate");
            assert!(
                err.to_string().contains("failed to get feature"),
                "unexpected error: {err:#}"
            );

            test_attr.twin.waiting_for_reboot = true;
            block_on(test_attr.twin.handle_connection_status(status))
                .expect("ValidateUpdate must be skipped while a reboot is pending");
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[test]
    fn command_requests_stay_pending_test() {
        let (tx, rx) = mpsc::channel(TEST_CHANNEL_SIZE);
        drop(tx);

        let mut requests = Twin::select_command_requests(vec![ReceiverStream::new(rx).boxed()]);

        assert!(
            requests.next().now_or_never().is_none(),
            "command requests must stay pending after all senders are gone"
        );
    }

    // a fixed limit: Twin::new takes the wait-online timeout and the uptime of the host
    const OFFLINE_LIMIT: Duration = Duration::from_secs(300);

    #[tokio::test(flavor = "multi_thread")]
    async fn connection_status_drives_offline_deadline_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            test_attr.twin.offline = offline::OfflineTracker::new(
                std::time::Instant::now(),
                Some(OFFLINE_LIMIT),
                OFFLINE_LIMIT,
            );

            block_on(
                test_attr
                    .twin
                    .handle_connection_status(AuthenticationStatus::Authenticated),
            )
            .expect("handle Authenticated");
            assert!(
                test_attr.twin.offline.deadline().is_none(),
                "Authenticated must stop the offline deadline"
            );

            let lost =
                AuthenticationStatus::Unauthenticated(UnauthenticatedReason::CommunicationError);
            block_on(test_attr.twin.handle_connection_status(lost))
                .expect("handle Unauthenticated");
            assert!(
                test_attr.twin.offline.deadline().is_some(),
                "a lost connection must start the offline deadline"
            );
        };

        TestCase::run(
            test_files,
            vec![],
            vec![("SUPPRESS_FACTORY_RESET", "true")],
            expect,
            test,
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn offline_deadline_survives_client_reset_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
            mock.expect_shutdown().times(1).returning(|_| ());
        };

        let test = |test_attr: &mut TestConfig| {
            let ctx = MockMyIotHub::builder_context();
            ctx.expect().times(1).returning(MyIotHubBuilder::default);
            let (_senders, mut observers) = ClientObservers::channels();
            let twin = &mut test_attr.twin;
            twin.offline = offline::OfflineTracker::new(
                std::time::Instant::now(),
                Some(OFFLINE_LIMIT),
                OFFLINE_LIMIT,
            );

            block_on(twin.handle_connection_status(AuthenticationStatus::Authenticated))
                .expect("handle Authenticated");
            let restart = block_on(twin.handle_connection_status(
                AuthenticationStatus::Unauthenticated(UnauthenticatedReason::BadCredential),
            ))
            .expect("handle BadCredential");
            assert!(restart, "BadCredential must reset the client");
            let deadline = twin.offline.deadline();
            assert!(
                deadline.is_some(),
                "a lost connection must start the offline deadline"
            );

            let _builder = block_on(twin.reset_client_with_delay(&mut observers, None));
            block_on(
                twin.handle_connection_status(AuthenticationStatus::Unauthenticated(
                    UnauthenticatedReason::NoNetwork,
                )),
            )
            .expect("handle Unauthenticated of the new client");
            assert_eq!(
                twin.offline.deadline(),
                deadline,
                "a client reset must keep the deadline of the running outage"
            );

            let deadline = deadline.expect("deadline");
            assert!(
                twin.offline.expired(deadline).is_some(),
                "a passed deadline must warn"
            );
            assert!(
                twin.offline.deadline().is_none(),
                "the deadline must warn only once per outage"
            );

            let mut client = MockMyIotHub::default();
            client.expect_twin_report().returning(|_| Ok(()));
            twin.client = Some(client);
        };

        TestCase::run(
            test_files,
            vec![],
            vec![("SUPPRESS_FACTORY_RESET", "true")],
            expect,
            test,
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_wait_online_timeout_changes_offline_limit_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            // the service file must name the env file, else the timeout is not read from it
            let env_file = test_attr.dir.join("systemd-networkd-wait-online.env");
            let service_file = test_attr.dir.join("systemd-networkd-wait-online.service");
            let service = std::fs::read_to_string(&service_file)
                .expect("read service file")
                .replace(
                    "/etc/omnect/systemd-networkd-wait-online.env",
                    &env_file.to_string_lossy(),
                );
            std::fs::write(&service_file, service).expect("write service file");
            crate::common::set_env_var("ENV_FILE_PATH", &env_file);

            let set_timeout = |twin: &mut Twin, secs| {
                block_on(twin.handle_request(CommandRequest {
                    command: Command::SetWaitOnlineTimeout(reboot::SetWaitOnlineTimeoutCommand {
                        timeout_secs: Some(secs),
                    }),
                    reply: None,
                }))
                .expect("handle set_wait_online_timeout");
            };
            let lose_connection = |twin: &mut Twin| {
                block_on(twin.handle_connection_status(AuthenticationStatus::Authenticated))
                    .expect("handle Authenticated");
                block_on(
                    twin.handle_connection_status(AuthenticationStatus::Unauthenticated(
                        UnauthenticatedReason::NoNetwork,
                    )),
                )
                .expect("handle Unauthenticated");
            };

            const NEW_LIMIT_SECS: u64 = 600;
            let new_limit = Duration::from_secs(NEW_LIMIT_SECS);
            set_timeout(&mut test_attr.twin, NEW_LIMIT_SECS);
            let before = std::time::Instant::now();
            lose_connection(&mut test_attr.twin);
            let after = std::time::Instant::now();
            let deadline = test_attr.twin.offline.deadline().expect("deadline");
            assert!(
                before + new_limit <= deadline && deadline <= after + new_limit,
                "a new timeout must be the limit of the next outage"
            );

            set_timeout(&mut test_attr.twin, 0);
            lose_connection(&mut test_attr.twin);
            assert!(
                test_attr.twin.offline.deadline().is_none(),
                "timeout 0 must stop the offline warning"
            );

            crate::common::remove_env_var("ENV_FILE_PATH");
        };

        TestCase::run(
            test_files,
            vec![],
            vec![("SUPPRESS_FACTORY_RESET", "true")],
            expect,
            test,
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_bad_credential_restarts_client_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let test = |test_attr: &mut TestConfig| {
            for (reason, expected_restart) in [
                (UnauthenticatedReason::CommunicationError, false),
                (UnauthenticatedReason::BadCredential, true),
            ] {
                let restart = block_on(
                    test_attr
                        .twin
                        .handle_connection_status(AuthenticationStatus::Unauthenticated(reason)),
                )
                .expect("handle connection status");

                assert_eq!(
                    restart, expected_restart,
                    "unexpected client restart for {reason:?}"
                );
            }
        };

        TestCase::run(test_files, vec![], vec![], |_| {}, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn update_and_report_general_consent_failed_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/negative/history_consent.json",
        ];
        let env_vars = vec![
            ("SUPPRESS_SYSTEM_INFO", "true"),
            ("SUPPRESS_FACTORY_RESET", "true"),
            ("SUPPRESS_SSH_TUNNEL", "true"),
            ("SUPPRESS_NETWORK_STATUS", "true"),
            ("SUPPRESS_REBOOT", "true"),
            ("SUPPRESS_PROVISIONING_CONFIG", "true"),
            ("SUPPRESS_FIRMWARE_UPDATE", "true"),
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().times(3).returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            let err = block_on(async { test_attr.twin.connect_twin().await }).unwrap_err();

            assert!(err.chain().any(|e| {
                e.to_string()
                    .starts_with("failed to deserialize json from: ")
            }));
        };

        TestCase::run(test_files, vec![], env_vars, expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn consent_observe_history_file_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().times(10).returning(|_| Ok(()));

            mock.expect_twin_report()
                .with(eq(json!({
                    "device_update_consent": {
                        "user_consent_history": {
                            "swupdate": [
                                "1.2.3"
                            ]
                        }
                    }
                })))
                .times(1)
                .returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());

            let history_path = test_attr.dir.join("history_consent.json");

            serde_json::to_writer_pretty(
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&history_path)
                    .expect("open history_consent.json for write"),
                &json!({
                    "user_consent_history": {
                        "swupdate": [
                            "1.2.3"
                        ]
                    }
                }),
            )
            .expect("serialize history_consent.json");

            // FsWatcher is a no-op in mock builds; dispatch the FsEvent directly
            assert!(
                block_on(async {
                    test_attr
                        .twin
                        .features
                        .get_mut(&TypeId::of::<consent::DeviceUpdateConsent>())
                        .expect("consent feature present")
                        .command(&Command::FsEvent(FsEventCommand {
                            kind: FsEventKind::FileModified,
                            feature_id: TypeId::of::<consent::DeviceUpdateConsent>(),
                            path: history_path,
                        }))
                        .await
                })
                .is_ok()
            );
        };

        TestCase::run(test_files, vec![], vec![], expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn consent_direct_method_test() {
        let test_files = vec![
            "testfiles/positive/os-release",
            "testfiles/positive/consent_conf.json",
            "testfiles/positive/request_consent.json",
            "testfiles/positive/history_consent.json",
        ];

        let test_dirs = vec!["testfiles/positive/test_component"];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().times(10).returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            assert!(block_on(async { test_attr.twin.connect_twin().await }).is_ok());

            let (tx, _rx) = tokio::sync::oneshot::channel();

            assert!(
                block_on(async {
                    test_attr
                        .twin
                        .handle_request(CommandRequest {
                            command: feature::Command::from_direct_method(&DirectMethod {
                                name: "user_consent".to_string(),
                                payload: json!({"test_component": "1.0.0"}),
                                responder: tx,
                            })
                            .unwrap(),
                            reply: None,
                        })
                        .await
                })
                .is_ok()
            );
        };

        TestCase::run(test_files, test_dirs, vec![], expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_reboot_command_keeps_handling_requests_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            // fails since no update was loaded before
            let (tx, rx) = tokio::sync::oneshot::channel();
            let result = block_on(async {
                test_attr
                    .twin
                    .handle_request(CommandRequest {
                        command: Command::RunFirmwareUpdate(firmware_update::RunUpdateCommand {
                            validate_iothub_connection: false,
                        }),
                        reply: Some(tx),
                    })
                    .await
            });
            assert!(result.is_ok(), "run loop must survive a failed command");
            block_on(rx)
                .expect("reply channel must not be dropped")
                .expect_err("run update without loaded update must fail");
            assert!(
                !test_attr.twin.waiting_for_reboot,
                "failed command must not block further requests"
            );
        };

        TestCase::run(test_files, vec![], vec![], expect, test);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reboot_command_blocks_further_requests_test() {
        let test_files = vec!["testfiles/positive/os-release"];

        let expect = |mock: &mut MockMyIotHub| {
            mock.expect_twin_report().returning(|_| Ok(()));
        };

        let test = |test_attr: &mut TestConfig| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let result = block_on(async {
                test_attr
                    .twin
                    .handle_request(CommandRequest {
                        command: Command::Reboot,
                        reply: Some(tx),
                    })
                    .await
            });
            assert!(result.is_ok(), "reboot request must succeed");
            block_on(rx)
                .expect("reply channel must not be dropped")
                .expect("reboot must succeed");
            assert!(
                test_attr.twin.waiting_for_reboot,
                "successful reboot must block further requests"
            );
        };

        TestCase::run(test_files, vec![], vec![], expect, test);
    }

    #[cfg(test)]
    mod test {
        use regex::Regex;

        #[test]
        fn test_utc_regex() {
            let time_string = "2023-09-12T23:59:00Z";

            let re = Regex::new(super::UTC_REGEX).unwrap();
            assert!(re.is_match(time_string));
        }

        #[test]
        fn test_utc_regex_with_sub_second_places() {
            let time_string = "2023-09-12T23:59:00.1234Z";

            let re = Regex::new(super::UTC_REGEX).unwrap();
            assert!(re.is_match(time_string));
        }

        #[test]
        fn test_utc_regex_with_many_sub_second_places() {
            let time_string = "2023-09-12T23:59:00.123456789123456789Z";

            let re = Regex::new(super::UTC_REGEX).unwrap();
            assert!(re.is_match(time_string));
        }

        #[test]
        fn test_utc_regex_with_positive_offset() {
            let time_string = "2023-09-12T23:59:00.1234+13:20";

            let re = Regex::new(super::UTC_REGEX).unwrap();
            assert!(re.is_match(time_string));
        }

        #[test]
        fn test_utc_regex_with_negative_offset() {
            let time_string = "2023-09-12T23:59:00.1234-13:20";

            let re = Regex::new(super::UTC_REGEX).unwrap();
            assert!(re.is_match(time_string));
        }
    }
}
