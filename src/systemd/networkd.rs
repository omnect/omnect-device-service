use anyhow::{Context, Result, bail, ensure};
use freedesktop_entry_parser::parse_entry;
use log::warn;
use std::{env, time::Duration};

pub const DEFAULT_WAIT_ONLINE_TIMEOUT: Duration = Duration::from_secs(300);
const WAIT_ONLINE_TIMEOUT_KEY: &str = "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS";

macro_rules! service_file_path {
    () => {
        env::var("WAIT_ONLINE_SERVICE_FILE_PATH")
            .unwrap_or("/lib/systemd/system/systemd-networkd-wait-online.service".to_string())
    };
}

macro_rules! env_file_path {
    () => {
        env::var("ENV_FILE_PATH")
            .unwrap_or("/etc/omnect/systemd-networkd-wait-online.env".to_string())
    };
}

#[cfg(not(feature = "mock"))]
pub async fn networkd_interfaces() -> Result<serde_json::Value> {
    use log::debug;

    let result = crate::systemd::system_connection()
        .await?
        .call_method(
            Some("org.freedesktop.network1"),
            "/org/freedesktop/network1",
            Some("org.freedesktop.network1.Manager"),
            "Describe",
            &(),
        )
        .await
        .context("networkd_interfaces: call_method() failed")?;

    debug!("networkd_interfaces: succeeded");
    serde_json::from_str(
        result
            .body()
            .deserialize()
            .context("networkd_interfaces: cannot deserialize body")?,
    )
    .context("networkd_interfaces: cannot parse network description")
}

#[cfg(feature = "mock")]
pub async fn networkd_interfaces() -> Result<serde_json::Value> {
    crate::common::from_json_file("testfiles/positive/systemd-networkd-link-description.json")
}

#[cfg(not(feature = "mock"))]
pub async fn networkd_signal_stream() -> Result<zbus::MessageStream> {
    use std::num::NonZeroUsize;

    const SIGNAL_QUEUE_CAPACITY: NonZeroUsize = NonZeroUsize::new(64).unwrap();

    let conn = crate::systemd::system_connection().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.network1")
        .build()
        .context("networkd_signal_stream: invalid match rule")?;
    zbus::MessageStream::for_match_rule(rule, &conn, Some(SIGNAL_QUEUE_CAPACITY))
        .await
        .context("networkd_signal_stream: for_match_rule() failed")
}

pub fn networkd_wait_online_timeout() -> Result<Option<Duration>> {
    /*
       we expect systemd-networkd-wait-online.service file to be present.
       we expect the following entries:
           - EnvironmentFile=-/etc/omnect/systemd-networkd-wait-online.env
           - ExecStart= ... --timeout=${OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS:-<DEFAULT_WAIT_ONLINE_TIMEOUT>}
    */
    let service_file_path = &service_file_path!();
    let env_file_path = &env_file_path!();

    let Ok(entry) = parse_entry(service_file_path) else {
        bail!("service file missing: {service_file_path}");
    };

    let Some(service_section) = entry.section("Service") else {
        bail!("Service section missing");
    };

    let Some(exec_start_entry) = service_section.attr("ExecStart").first() else {
        bail!("ExecStart entry missing");
    };

    let expected_timeout = format!(
        "--timeout=${{OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS:-{}}}",
        DEFAULT_WAIT_ONLINE_TIMEOUT.as_secs()
    );
    ensure!(
        exec_start_entry.contains(&expected_timeout),
        "unexpected timeout config in ExecStart: {exec_start_entry}"
    );

    let Some(env_file_entry) = service_section.attr("EnvironmentFile").first() else {
        bail!("EnvironmentFile entry missing");
    };

    ensure!(
        env_file_entry.contains(env_file_path),
        "unexpected path in EnvironmentFile: {env_file_entry}"
    );

    let Ok(env) = std::fs::read_to_string(env_file_path) else {
        return Ok(Some(DEFAULT_WAIT_ONLINE_TIMEOUT));
    };

    Ok(parse_wait_online_timeout(&env))
}

pub fn set_networkd_wait_online_timeout(timeout: Option<Duration>) -> Result<()> {
    let env_file_path = &env_file_path!();
    let secs = timeout.unwrap_or_default().as_secs();
    let env = match std::fs::read_to_string(env_file_path) {
        Ok(env) => Some(env),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // keeps the direct method usable; systemd skips the whole file if an assignment has invalid UTF-8
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            warn!("{env_file_path} has invalid UTF-8, write a new file");
            None
        }
        Err(e) => return Err(e).context("cannot read env file"),
    };

    std::fs::write(env_file_path, set_wait_online_timeout(env.as_deref(), secs))
        .context("cannot write env file")
}

// systemd ends a line at \n or \r
fn env_lines(env: &str) -> impl DoubleEndedIterator<Item = &str> {
    env.lines().flat_map(|line| line.split('\r'))
}

fn wait_online_timeout_value(line: &str) -> Option<&str> {
    line.trim_start()
        .strip_prefix(WAIT_ONLINE_TIMEOUT_KEY)?
        .trim_start()
        .strip_prefix('=')
        .map(str::trim)
}

fn parse_wait_online_timeout(env: &str) -> Option<Duration> {
    let default = Some(DEFAULT_WAIT_ONLINE_TIMEOUT);

    // systemd uses the last assignment
    let Some(value) = env_lines(env).rev().find_map(wait_online_timeout_value) else {
        return default;
    };

    // unquoted, in double or in single quotes, as systemd EnvironmentFile= accepts it
    let secs = ['"', '\'']
        .into_iter()
        .find_map(|q| value.strip_prefix(q)?.strip_suffix(q))
        .unwrap_or(value);

    // the unit uses the default for an empty value: ${OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS:-300}
    if secs.is_empty() {
        return default;
    }

    match secs.parse::<u64>() {
        Ok(0) => None,
        Ok(secs) => Some(Duration::from_secs(secs)),
        Err(_) => {
            warn!("invalid {WAIT_ONLINE_TIMEOUT_KEY} value {value}, use default");
            default
        }
    }
}

fn set_wait_online_timeout(env: Option<&str>, secs: u64) -> String {
    let assignment = format!("{WAIT_ONLINE_TIMEOUT_KEY}=\"{secs}\"");
    let mut assigned = false;

    let mut lines = env_lines(env.unwrap_or_default().trim_end_matches(['\n', '\r']))
        .map(|line| {
            if wait_online_timeout_value(line).is_some() {
                assigned = true;
                assignment.as_str()
            } else {
                line
            }
        })
        .collect::<Vec<_>>();

    if !assigned {
        lines.push(&assignment);
    }

    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn networkd_wait_online_timeout_invalid_input() {
        crate::common::set_env_var("WAIT_ONLINE_SERVICE_FILE_PATH", "");
        assert!(
            networkd_wait_online_timeout()
                .unwrap_err()
                .to_string()
                .starts_with("service file missing")
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-no-execstart.service",
        );
        assert!(
            networkd_wait_online_timeout()
                .unwrap_err()
                .to_string()
                .starts_with("ExecStart entry missing")
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-invalid-timeout.service",
        );
        assert!(
            networkd_wait_online_timeout()
                .unwrap_err()
                .to_string()
                .starts_with("unexpected timeout config in ExecStart")
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-no-envfile.service",
        );
        assert!(
            networkd_wait_online_timeout()
                .unwrap_err()
                .to_string()
                .starts_with("EnvironmentFile entry missing")
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-invalid-envfile.service",
        );
        assert!(
            networkd_wait_online_timeout()
                .unwrap_err()
                .to_string()
                .starts_with("unexpected path in EnvironmentFile")
        );

        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-invalid-default-timeout.service",
        );
        crate::common::set_env_var(
            "ENV_FILE_PATH",
            "testfiles/negative/systemd-networkd-wait-online-invalid-timeout.env",
        );
        assert_eq!(
            networkd_wait_online_timeout().unwrap(),
            Some(DEFAULT_WAIT_ONLINE_TIMEOUT)
        );

        crate::common::remove_env_var("WAIT_ONLINE_SERVICE_FILE_PATH");
        crate::common::remove_env_var("ENV_FILE_PATH");
    }

    #[test]
    fn networkd_wait_online_timeout_ok() {
        let _ = fs::remove_file("/tmp/systemd-networkd-wait-online1.env");
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online-no-envfile.service",
        );
        crate::common::set_env_var("ENV_FILE_PATH", "/tmp/systemd-networkd-wait-online1.env");
        assert_eq!(
            networkd_wait_online_timeout().unwrap(),
            Some(Duration::from_secs(300))
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online-env1.service",
        );
        crate::common::set_env_var(
            "ENV_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online1.env",
        );
        assert_eq!(
            networkd_wait_online_timeout().unwrap(),
            Some(Duration::from_secs(1))
        );
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online-env2.service",
        );
        crate::common::set_env_var(
            "ENV_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online2.env",
        );
        assert_eq!(networkd_wait_online_timeout().unwrap(), None);
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online-env3.service",
        );
        crate::common::set_env_var(
            "ENV_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online3.env",
        );
        assert_eq!(
            networkd_wait_online_timeout().unwrap(),
            Some(Duration::from_secs(300))
        );

        crate::common::remove_env_var("WAIT_ONLINE_SERVICE_FILE_PATH");
        crate::common::remove_env_var("ENV_FILE_PATH");
    }

    #[test]
    fn set_networkd_wait_online_timeout_ok() {
        let _ = fs::remove_file("/tmp/systemd-networkd-wait-online1.env");
        crate::common::set_env_var(
            "WAIT_ONLINE_SERVICE_FILE_PATH",
            "testfiles/positive/systemd-networkd-wait-online-no-envfile.service",
        );
        crate::common::set_env_var("ENV_FILE_PATH", "/tmp/systemd-networkd-wait-online1.env");
        assert!(set_networkd_wait_online_timeout(Some(Duration::from_secs(100))).is_ok());
        assert_eq!(
            fs::read_to_string("/tmp/systemd-networkd-wait-online1.env").unwrap(),
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"100\"\n"
        );
        assert!(set_networkd_wait_online_timeout(None).is_ok());
        assert_eq!(
            fs::read_to_string("/tmp/systemd-networkd-wait-online1.env").unwrap(),
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"0\"\n"
        );

        std::fs::write("/tmp/systemd-networkd-wait-online1.env", "env=1").unwrap();
        assert!(set_networkd_wait_online_timeout(None).is_ok());
        assert_eq!(
            fs::read_to_string("/tmp/systemd-networkd-wait-online1.env").unwrap(),
            "env=1\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"0\"\n"
        );

        std::fs::write(
            "/tmp/systemd-networkd-wait-online1.env",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=abc",
        )
        .unwrap();
        assert!(set_networkd_wait_online_timeout(Some(Duration::from_secs(5))).is_ok());
        assert_eq!(
            fs::read_to_string("/tmp/systemd-networkd-wait-online1.env").unwrap(),
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"5\"\n"
        );

        std::fs::write(
            "/tmp/systemd-networkd-wait-online1.env",
            b"A=caf\xe9\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"60\"\n",
        )
        .unwrap();
        assert!(set_networkd_wait_online_timeout(Some(Duration::from_secs(5))).is_ok());
        assert_eq!(
            fs::read_to_string("/tmp/systemd-networkd-wait-online1.env").unwrap(),
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"5\"\n"
        );

        crate::common::remove_env_var("WAIT_ONLINE_SERVICE_FILE_PATH");
        crate::common::remove_env_var("ENV_FILE_PATH");
    }

    #[test]
    fn parse_wait_online_timeout_forms() {
        let cases = [
            ("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"120\"", Some(120)),
            ("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=120", Some(120)),
            ("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS='120'", Some(120)),
            ("  OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS = 120  ", Some(120)),
            (
                "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"120\"\r\nB=1\r\n",
                Some(120),
            ),
            (
                "A=\"foo\"\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=120\nB=1",
                Some(120),
            ),
            ("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=0", None),
            ("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS='0'", None),
            (
                "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=10\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS='20'",
                Some(20),
            ),
            // the last assignment counts even if it is invalid
            (
                "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=10\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=5min",
                Some(DEFAULT_WAIT_ONLINE_TIMEOUT.as_secs()),
            ),
        ];
        for (env, secs) in cases {
            assert_eq!(
                parse_wait_online_timeout(env),
                secs.map(Duration::from_secs),
                "{env}"
            );
        }

        for env in [
            "",
            "A=1",
            "#OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=120",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS_OLD=120",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"\"",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=''",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"5min\"",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=5min",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=-5",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"120'",
        ] {
            assert_eq!(
                parse_wait_online_timeout(env),
                Some(DEFAULT_WAIT_ONLINE_TIMEOUT),
                "{env}"
            );
        }
    }

    #[test]
    fn set_wait_online_timeout_forms() {
        let line = "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"30\"";
        assert_eq!(set_wait_online_timeout(None, 30), format!("{line}\n"));
        for env in [
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"120\"",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=120\n",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS='120'\r\n",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=5min",
            "OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=",
        ] {
            assert_eq!(
                set_wait_online_timeout(Some(env), 30),
                format!("{line}\n"),
                "{env}"
            );
        }
        assert_eq!(
            set_wait_online_timeout(
                Some(
                    "A=1\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=10\nB=2\nOMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=\"20\r"
                ),
                30
            ),
            format!("A=1\n{line}\nB=2\n{line}\n")
        );
        assert_eq!(
            set_wait_online_timeout(Some("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS=10\rB=2\n"), 30),
            format!("{line}\nB=2\n")
        );
        assert_eq!(
            set_wait_online_timeout(Some("A=1\n"), 30),
            format!("A=1\n{line}\n")
        );
        assert_eq!(
            set_wait_online_timeout(Some("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS_OLD=1"), 30),
            format!("OMNECT_WAIT_ONLINE_TIMEOUT_IN_SECS_OLD=1\n{line}\n")
        );
    }
}
