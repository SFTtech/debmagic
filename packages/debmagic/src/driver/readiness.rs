//! Container startup readiness checks shared across container drivers.

use std::future::Future;
use std::io;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, BufReader};

/// Wait until `probe` succeeds (returns `Ok(0)`), retrying every 200ms up to
/// `timeout`. Shared by container drivers for `--startup-ready=boot`.
pub(super) async fn wait_exec_ready<F, Fut>(
    container_desc: &str,
    timeout: Duration,
    mut probe: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<i32>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        match probe().await {
            Ok(0) => return Ok(()),
            _ if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Ok(exit_code) => anyhow::bail!(
                "{container_desc} did not become ready for exec within {}s (exit code {exit_code})",
                timeout.as_secs()
            ),
            Err(error) => anyhow::bail!(
                "{container_desc} did not become ready for exec within {}s: {error}",
                timeout.as_secs()
            ),
        }
    }
}

/// Wait for container networking to become routable (a global non-loopback IP
/// address and a default IPv4/IPv6 route) without host-side polling.
///
/// Prefers `systemd-networkd-wait-online` when `systemd-networkd` is active;
/// otherwise checks `ip route`/`ip addr` directly and, if not yet up, listens
/// to netlink events via `ip monitor address route` bounded by `timeout`.
pub(super) async fn wait_network_ready_via_exec<F, Fut>(
    container_desc: &str,
    timeout: Duration,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
    Fut: Future<Output = io::Result<tokio::process::Child>>,
{
    async fn run_capture<F, Fut>(spawn: &mut F, cmd: &[&str]) -> io::Result<std::process::Output>
    where
        F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
        Fut: Future<Output = io::Result<tokio::process::Child>>,
    {
        let argv = cmd.iter().map(|s| (*s).to_string()).collect();
        spawn(argv, None, Stdio::null(), Stdio::piped())
            .await?
            .wait_with_output()
            .await
    }

    async fn has_routable_network<F, Fut>(spawn: &mut F) -> Option<bool>
    where
        F: FnMut(Vec<String>, Option<String>, Stdio, Stdio) -> Fut,
        Fut: Future<Output = io::Result<tokio::process::Child>>,
    {
        let addr4 = run_capture(spawn, &["ip", "-4", "addr", "show", "scope", "global"])
            .await
            .ok()?;
        let addr6 = run_capture(spawn, &["ip", "-6", "addr", "show", "scope", "global"])
            .await
            .ok()?;
        let route4 = run_capture(spawn, &["ip", "-4", "route", "show", "default"])
            .await
            .ok()?;
        let route6 = run_capture(spawn, &["ip", "-6", "route", "show", "default"])
            .await
            .ok()?;
        if !addr4.status.success() && !addr6.status.success() {
            return None;
        }
        let has_v4 = !addr4.stdout.is_empty() && !route4.stdout.is_empty();
        let has_v6 = !addr6.stdout.is_empty() && !route6.stdout.is_empty();
        Some(has_v4 || has_v6)
    }

    // Fast path: already routable right after start (common for Docker and
    // already-configured LXD containers).
    match has_routable_network(&mut spawn_exec).await {
        Some(true) => return Ok(()),
        None => {
            // Minimal rootfs without `iproute2` (e.g. slim Docker image): check
            // `/proc/net/route` directly for a default IPv4 route (dst 00000000).
            if let Ok(out) = run_capture(&mut spawn_exec, &["cat", "/proc/net/route"]).await
                && out.status.success()
                && proc_net_route_has_default(&String::from_utf8_lossy(&out.stdout))
            {
                return Ok(());
            }
            anyhow::bail!(
                "{container_desc} has no `ip` command and no default route in /proc/net/route; \
                 install iproute2 or disable --startup-ready=network"
            );
        }
        Some(false) => {}
    }

    // Event-driven path 1: systemd-networkd-wait-online (standard on Ubuntu /
    // Debian systemd containers). Only use when systemd-networkd is active,
    // otherwise wait-online blocks even on configured static/Docker links.
    let deadline = Instant::now() + timeout;
    let timeout_secs = timeout.as_secs().max(1);
    let networkd_active = run_capture(
        &mut spawn_exec,
        &["systemctl", "is-active", "--quiet", "systemd-networkd"],
    )
    .await
    .is_ok_and(|out| out.status.success());
    if networkd_active {
        let timeout_arg = format!("--timeout={timeout_secs}");
        for bin in [
            "/usr/lib/systemd/systemd-networkd-wait-online",
            "/lib/systemd/systemd-networkd-wait-online",
        ] {
            if let Ok(out) = run_capture(
                &mut spawn_exec,
                &[bin, "--any", "-q", "-o", "routable", &timeout_arg],
            )
            .await
                && out.status.success()
            {
                // Verify a default route exists too (`routable` only guarantees
                // a routable address; DHCP/RA default route can arrive a moment later).
                if has_routable_network(&mut spawn_exec).await == Some(true) {
                    return Ok(());
                }
                break;
            }
        }
    }

    // Event-driven path 2: subscribe to RTNETLINK events via `ip monitor`
    // bounded by `timeout`, then re-check the current state (eliminating the
    // subscribe-vs-state race) and wake on each address/route event.
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .max(1)
        .to_string();
    let mut monitor = spawn_exec(
        vec![
            "timeout".into(),
            remaining,
            "ip".into(),
            "monitor".into(),
            "address".into(),
            "route".into(),
        ],
        None,
        Stdio::null(),
        Stdio::piped(),
    )
    .await
    .with_context(|| format!("starting `ip monitor` inside {container_desc} failed"))?;

    // Re-check once `ip monitor` is listening so events occurring before spawn
    // are never missed.
    if has_routable_network(&mut spawn_exec).await == Some(true) {
        let _ = monitor.kill().await;
        let _ = monitor.wait().await;
        return Ok(());
    }

    let stdout = monitor.stdout.take().expect("monitor stdout is piped");
    let mut lines = BufReader::new(stdout).lines();
    let mut ready = false;
    while let Ok(Some(line)) = lines.next_line().await {
        if (line.contains("default ") || line.contains("scope global"))
            && has_routable_network(&mut spawn_exec).await == Some(true)
        {
            ready = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    let _ = monitor.kill().await;
    let _ = monitor.wait().await;

    if ready || has_routable_network(&mut spawn_exec).await == Some(true) {
        return Ok(());
    }
    anyhow::bail!(
        "{container_desc} network did not become ready (global IP and default route) within {}s",
        timeout.as_secs()
    )
}

fn proc_net_route_has_default(table: &str) -> bool {
    table
        .lines()
        .skip(1)
        .any(|line| line.split_whitespace().nth(1) == Some("00000000"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_route_detects_default_gateway() {
        let with_default = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";
        let without_default = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
";
        assert!(proc_net_route_has_default(with_default));
        assert!(!proc_net_route_has_default(without_default));
    }
}
