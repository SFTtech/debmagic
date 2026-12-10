//! Container startup readiness checks shared across container drivers.

use std::io::{self, BufRead, BufReader};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::Context;

/// Wait until `probe` succeeds (returns `Ok(0)`), retrying every 200ms up to
/// `timeout`. Shared by container drivers for `--startup-ready=boot`.
pub(super) fn wait_exec_ready(
    container_desc: &str,
    timeout: Duration,
    mut probe: impl FnMut() -> io::Result<i32>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match probe() {
            Ok(0) => return Ok(()),
            _ if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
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
pub(super) fn wait_network_ready_via_exec<F>(
    container_desc: &str,
    timeout: Duration,
    mut spawn_exec: F,
) -> anyhow::Result<()>
where
    F: FnMut(&[&str], Option<&str>, Stdio, Stdio) -> io::Result<std::process::Child>,
{
    let run_capture = |spawn: &mut F, cmd: &[&str]| -> io::Result<std::process::Output> {
        spawn(cmd, None, Stdio::null(), Stdio::piped())?.wait_with_output()
    };

    let has_routable_network = |spawn: &mut F| -> Option<bool> {
        let addr4 = run_capture(spawn, &["ip", "-4", "addr", "show", "scope", "global"]).ok()?;
        let addr6 = run_capture(spawn, &["ip", "-6", "addr", "show", "scope", "global"]).ok()?;
        let route4 = run_capture(spawn, &["ip", "-4", "route", "show", "default"]).ok()?;
        let route6 = run_capture(spawn, &["ip", "-6", "route", "show", "default"]).ok()?;
        if !addr4.status.success() && !addr6.status.success() {
            return None;
        }
        let has_v4 = !addr4.stdout.is_empty() && !route4.stdout.is_empty();
        let has_v6 = !addr6.stdout.is_empty() && !route6.stdout.is_empty();
        Some(has_v4 || has_v6)
    };

    // Fast path: already routable right after start (common for Docker and
    // already-configured LXD containers).
    match has_routable_network(&mut spawn_exec) {
        Some(true) => return Ok(()),
        None => {
            // Minimal rootfs without `iproute2` (e.g. slim Docker image): check
            // `/proc/net/route` directly for a default IPv4 route (dst 00000000).
            if let Ok(out) = run_capture(&mut spawn_exec, &["cat", "/proc/net/route"])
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
            ) && out.status.success()
            {
                // Verify a default route exists too (`routable` only guarantees
                // a routable address; DHCP/RA default route can arrive a moment later).
                if has_routable_network(&mut spawn_exec) == Some(true) {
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
        &["timeout", &remaining, "ip", "monitor", "address", "route"],
        None,
        Stdio::null(),
        Stdio::piped(),
    )
    .with_context(|| format!("starting `ip monitor` inside {container_desc} failed"))?;

    // Re-check once `ip monitor` is listening so events occurring before spawn
    // are never missed.
    if has_routable_network(&mut spawn_exec) == Some(true) {
        let _ = monitor.kill();
        let _ = monitor.wait();
        return Ok(());
    }

    let stdout = monitor.stdout.take().expect("monitor stdout is piped");
    let lines = BufReader::new(stdout).lines();
    let mut ready = false;
    for line in lines {
        let Ok(line) = line else { break };
        if (line.contains("default ") || line.contains("scope global"))
            && has_routable_network(&mut spawn_exec) == Some(true)
        {
            ready = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    let _ = monitor.kill();
    let _ = monitor.wait();

    if ready || has_routable_network(&mut spawn_exec) == Some(true) {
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
