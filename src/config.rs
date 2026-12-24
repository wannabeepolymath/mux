use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

use clap::builder::RangedU64ValueParser;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

/// The longest that any duration may be set to, in seconds. Far below what
/// overflows the clock when it is added to the current time.
const DAY: u64 = 86_400;

/// Where a backend listens: `host:port`, as the operator wrote it. A name is
/// looked up at each connect, so it need not resolve at startup.
#[derive(Clone)]
pub struct BackendAddr(String);

impl FromStr for BackendAddr {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let valid = s.rsplit_once(':').is_some_and(|(host, port)| {
            // The digits are checked because `parse` takes a sign.
            let port_ok = port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|port| port != 0);
            let v6 = host.strip_prefix('[').and_then(|ip| ip.strip_suffix(']'));
            port_ok && v6.map_or(is_name_or_ipv4(host), |ip| ip.parse::<Ipv6Addr>().is_ok())
        });
        valid.then(|| Self(s.to_owned())).ok_or(
            "expected host:port, where host is a DNS name (at most 253 bytes, and 63 \
             between dots), an IPv4 address or an IPv6 address in brackets, and port \
             is 1 to 65535",
        )
    }
}

impl BackendAddr {
    /// The address, unless it takes a lookup to know it.
    pub fn ip_address(&self) -> Option<SocketAddr> {
        self.0.parse().ok()
    }

    /// The same for all ways to write one address, or one name and port.
    fn normalized(&self) -> String {
        if let Some(address) = self.ip_address() {
            return address.to_string();
        }
        let (host, port) = self.0.rsplit_once(':').expect("checked by from_str");
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        format!("{host}:{}", port.trim_start_matches('0'))
    }
}

impl fmt::Display for BackendAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for BackendAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

fn is_name_or_ipv4(host: &str) -> bool {
    let in_label = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let name = host.strip_suffix('.').unwrap_or(host);
    let mut labels = name.split('.');
    // No top-level domain is a number: that is an address, or a mistyped one.
    let numeric = |label: &str| label.bytes().all(|b| b.is_ascii_digit());
    // The limits of DNS: no lookup finds a longer one.
    name.len() <= 253
        && labels
            .clone()
            .all(|label| (1..=63).contains(&label.len()) && label.bytes().all(in_label))
        && (!labels.next_back().is_some_and(numeric) || host.parse::<Ipv4Addr>().is_ok())
}

#[derive(Parser, Debug)]
#[command(
    name = "tts-multiplexer",
    about = "Chaos-resilient TTS streaming multiplexer"
)]
pub struct CliArgs {
    /// IP address that both ports listen on. 127.0.0.1 keeps them on this machine
    #[arg(long, default_value = "0.0.0.0")]
    pub bind: IpAddr,

    /// TCP port for client WebSocket connections: 1 to 65535, or 0 for any free one
    #[arg(long, default_value = "9000")]
    pub port: u16,

    /// TCP port for the health/metrics HTTP server: 1 to 65535, or 0 for any
    /// free one. Must differ from --port unless both are 0
    #[arg(long, default_value = "9001")]
    pub metrics_port: u16,

    /// Backends as host:port, comma-separated, at least one and none twice. The
    /// host is a DNS name, looked up at each connect, an IPv4 address or an IPv6
    /// address in brackets; the port is 1 to 65535
    #[arg(long, value_delimiter = ',', required = true)]
    pub backends: Vec<BackendAddr>,

    /// Longest time in seconds that a backend may send no audio during a request:
    /// 1 to 86400
    #[arg(long, default_value = "5", value_parser = clap::value_parser!(u64).range(1..=DAY))]
    pub hang_timeout_secs: u64,

    /// Failed requests in a row that open a backend's circuit: 1 or more
    #[arg(long, default_value = "3", value_parser = clap::value_parser!(u32).range(1..))]
    pub circuit_threshold: u32,

    /// Time in seconds that a circuit stays open before the backend is probed:
    /// 1 to 86400
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u64).range(1..=DAY))]
    pub circuit_cooldown_secs: u64,

    /// Max requests in the global queue: 1 to 1000000
    #[arg(long, default_value = "64", value_parser = RangedU64ValueParser::<usize>::new().range(1..=1_000_000))]
    pub max_queue_depth: usize,

    /// Longest time in seconds that a request may wait in the queue for a
    /// backend: 1 to 86400. After that it ends with an error. A retry waits anew.
    /// Without the flag a request waits until a backend takes it, or until
    /// every circuit is open: then it ends with an error at once.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=DAY))]
    pub queue_timeout_secs: Option<u64>,

    /// Max concurrent streams per client connection: 1 to 64
    // `MAX_WAITING` in `client/router.rs` depends on the maximum.
    #[arg(long, default_value = "4", value_parser = RangedU64ValueParser::<usize>::new().range(1..=64))]
    pub max_streams_per_conn: usize,

    /// Max simultaneous client connections: 1 or more. One accepted beyond that
    /// is closed at once, before the WebSocket handshake.
    #[arg(long, default_value = "1024", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_connections: u32,

    /// Max retries per request after an attempt that failed: 0 or more. A request
    /// that a backend gives back before it began does not use one, up to 3 times
    #[arg(long, default_value = "3")]
    pub max_retries: u32,

    /// Connection drain timeout in ms: 0 (no waiting for the drain) to 86400000.
    /// Bounded read-to-EOF window after the terminal frame so the multiplexer ends
    /// as the passive TCP closer.
    #[arg(long, default_value = "100", value_parser = clap::value_parser!(u64).range(..=1000 * DAY))]
    pub drain_timeout_ms: u64,

    /// Time in seconds that a connect to a backend may take, from the DNS lookup
    /// to the end of the WebSocket handshake: 1 to 86400
    #[arg(long, default_value = "3", value_parser = clap::value_parser!(u64).range(1..=DAY))]
    pub connect_timeout_secs: u64,

    /// Keep no standby connections. Without the flag each backend slot keeps a
    /// second, idle connection, which is closed when the slot's request ends: that
    /// frees a backend that a hung request would keep busy. The flag is for
    /// backends that do not accept a second connection
    #[arg(long)]
    pub no_standby: bool,

    /// Per-stream client-egress buffer size in bytes (drop-oldest at cap; a chunk
    /// that is larger is kept alone): 1 or more
    #[arg(long, default_value = "262144", value_parser = RangedU64ValueParser::<usize>::new().range(1..))]
    pub client_buffer_bytes: usize,

    /// Maximum time in seconds to wait for in-flight streams during graceful
    /// shutdown: 1 to 86400. After this, in-flight streams are force-cancelled and
    /// the process exits, within about one more second.
    #[arg(long, default_value = "30", value_parser = clap::value_parser!(u64).range(1..=DAY))]
    pub shutdown_timeout_secs: u64,

    /// Run everything in the one process. Without the flag the process that is
    /// started only binds the ports and runs the service in a child process, which
    /// it replaces when that is killed or crashes
    #[arg(long)]
    pub no_supervisor: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen_addr: SocketAddr,
    pub metrics_addr: SocketAddr,
    pub backend_addrs: Vec<BackendAddr>,
    pub hang_timeout: Duration,
    pub circuit_threshold: u32,
    pub circuit_cooldown: Duration,
    pub max_queue_depth: usize,
    pub queue_timeout: Option<Duration>,
    pub max_streams_per_conn: usize,
    pub max_connections: usize,
    pub max_retries: u32,
    pub drain_timeout: Duration,
    pub connect_timeout: Duration,
    /// Whether each backend slot keeps a second connection, see `connect_task`.
    pub standby: bool,
    pub client_buffer_bytes: usize,
    pub shutdown_timeout: Duration,
}

impl Config {
    /// Checks what clap cannot check flag by flag, and reports it as clap does.
    pub fn from_cli(args: CliArgs) -> Result<Self, clap::Error> {
        let refused = |why| Err(CliArgs::command().error(ErrorKind::ValueValidation, why));
        // Two that the system picks for 0 differ.
        if args.port == args.metrics_port && args.port != 0 {
            let port = args.port;
            return refused(format!(
                "--port and --metrics-port must differ: both are {port}"
            ));
        }
        for (i, addr) in args.backends.iter().enumerate() {
            let mut earlier = args.backends[..i].iter();
            if let Some(other) = earlier.find(|other| other.normalized() == addr.normalized()) {
                return refused(format!(
                    "'{other}' and '{addr}' in --backends are the same backend"
                ));
            }
        }

        Ok(Self {
            listen_addr: SocketAddr::new(args.bind, args.port),
            metrics_addr: SocketAddr::new(args.bind, args.metrics_port),
            backend_addrs: args.backends,
            hang_timeout: Duration::from_secs(args.hang_timeout_secs),
            circuit_threshold: args.circuit_threshold,
            circuit_cooldown: Duration::from_secs(args.circuit_cooldown_secs),
            max_queue_depth: args.max_queue_depth,
            queue_timeout: args.queue_timeout_secs.map(Duration::from_secs),
            max_streams_per_conn: args.max_streams_per_conn,
            max_connections: args.max_connections as usize,
            max_retries: args.max_retries,
            drain_timeout: Duration::from_millis(args.drain_timeout_ms),
            connect_timeout: Duration::from_secs(args.connect_timeout_secs),
            standby: !args.no_standby,
            client_buffer_bytes: args.client_buffer_bytes,
            shutdown_timeout: Duration::from_secs(args.shutdown_timeout_secs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_timeout_is_off_unless_set() {
        for (flags, secs) in [(&[][..], None), (&["--queue-timeout-secs", "7"], Some(7))] {
            let required = ["tts-multiplexer", "--backends", "127.0.0.1:9100"];
            let args = CliArgs::parse_from(required.iter().chain(flags));
            let config = Config::from_cli(args).unwrap();
            assert_eq!(config.queue_timeout, secs.map(Duration::from_secs));
        }
    }

    #[test]
    fn standby_is_on_unless_switched_off() {
        let backends = ["--backends", "127.0.0.1:9100"];
        assert!(parse(&backends).unwrap().standby);
        let off = [&backends[..], &["--no-standby"]].concat();
        assert!(!parse(&off).unwrap().standby);
    }

    #[test]
    fn max_connections_is_1024_unless_set_and_never_0() {
        let required = ["tts-multiplexer", "--backends", "127.0.0.1:9100"];
        for (flags, max) in [(&[][..], 1024), (&["--max-connections", "7"], 7)] {
            let args = CliArgs::parse_from(required.iter().chain(flags));
            assert_eq!(Config::from_cli(args).unwrap().max_connections, max);
        }
        let none = required.iter().chain(&["--max-connections", "0"]);
        assert!(CliArgs::try_parse_from(none).is_err());
    }

    /// What the service makes of a command line, or what it prints instead.
    fn parse(flags: &[&str]) -> Result<Config, String> {
        let args = CliArgs::try_parse_from(["tts-multiplexer"].iter().chain(flags));
        args.and_then(Config::from_cli).map_err(|e| {
            assert_eq!(e.exit_code(), 2);
            e.to_string()
        })
    }

    fn backends(list: &str) -> Result<Vec<String>, String> {
        let config = parse(&["--backends", list])?;
        Ok(config.backend_addrs.iter().map(|a| a.to_string()).collect())
    }

    /// Those of `run-all.sh` and `scripts/test-graceful-shutdown.sh`.
    #[test]
    fn command_lines_of_the_scripts_are_accepted() {
        let eight = (9100..9108).map(|port| format!("127.0.0.1:{port}"));
        let eight = eight.collect::<Vec<_>>().join(",");
        let three = "127.0.0.1:9100,127.0.0.1:9101,127.0.0.1:9102";
        for (metrics_port, list, more) in [
            ("9001", &eight[..], &[][..]),
            ("9199", three, &["--shutdown-timeout-secs", "30"]),
        ] {
            let ports = ["--port", "9000", "--metrics-port", metrics_port];
            let config = parse(&[&ports[..], &["--backends", list], more].concat()).unwrap();
            assert_eq!(config.listen_addr.to_string(), "0.0.0.0:9000");
            let metrics_addr = format!("0.0.0.0:{metrics_port}");
            assert_eq!(config.metrics_addr.to_string(), metrics_addr);
            assert_eq!(backends(list).unwrap().join(","), list);
        }
    }

    #[test]
    fn backend_is_a_name_or_an_address_with_a_port() {
        // 253 bytes.
        let longest = "a23456789.".repeat(25) + "abc";
        assert_eq!(longest.len(), 253);
        for list in [
            "localhost:9100,localhost:9101",
            "127.0.0.1:9100",
            "[::1]:9100",
            "tts-0.workers.svc.cluster.local.:9100,GPU_1:65535,10-0-0-1.example:1",
            // Not the same text: whether it is the same worker, only DNS knows.
            "localhost:9100,127.0.0.1:9100",
            "[::1]:9100,[::1]:9101",
            "tts:9100,tts:9101,tts.local:9100",
            &format!("{}:1", "a".repeat(63)),
            &format!("{longest}:1,{}.:2", &longest[1..]),
            &format!("{longest}.:1"),
        ] {
            assert_eq!(backends(list).unwrap().join(","), list);
        }
        assert_eq!(backends("a:1, b:2 ").unwrap(), ["a:1", "b:2"]);

        for entry in [
            "",
            "localhost",
            "127.0.0.1",
            "[::1]",
            ":9100",
            ".:9100",
            "a..b:9100",
            "localhost:",
            "localhost:0",
            "localhost:+1",
            "localhost:65536",
            "::1:9100",
            "[]:9100",
            "[localhost]:9100",
            "127.0.0.256:9100",
            "10.0.1:9100",
            "http://localhost:9100",
            "user@localhost:9100",
            "local host:9100",
            &format!("{}:9100", "a".repeat(64)),
            &format!("a{longest}:9100"),
            &format!("a{longest}.:9100"),
        ] {
            let error = backends(&format!("good:1,{entry}")).expect_err(entry);
            assert!(error.contains("--backends"), "{error}");
            assert!(error.contains(&format!("'{entry}'")), "{error}");
        }
        assert!(parse(&[]).unwrap_err().contains("--backends"));
    }

    /// The startup line shows the whole configuration like this.
    #[test]
    fn backends_are_shown_as_they_were_written() {
        let config = parse(&["--backends", "127.0.0.1:9100,TTS.local.:09101"]).unwrap();
        let shown = format!("{config:?}");
        let expected = r#"backend_addrs: ["127.0.0.1:9100", "TTS.local.:09101"]"#;
        assert!(shown.contains(expected), "{shown}");
    }

    #[test]
    fn same_backend_twice_is_refused() {
        for (first, second) in [
            ("127.0.0.1:9100", "127.0.0.1:9100"),
            ("127.0.0.1:9100", "127.0.0.1:09100"),
            ("localhost:9100", "LocalHost:9100"),
            ("localhost:9100", "localhost.:9100"),
            ("localhost:9100", "localhost:09100"),
            ("[::a]:9100", "[::A]:9100"),
            ("[::1]:9100", "[0:0:0:0:0:0:0:1]:9100"),
        ] {
            let list = format!("{first},b:1, {second}");
            let error = backends(&list).expect_err(&list);
            assert!(error.contains("--backends"), "{error}");
            for entry in [first, second] {
                assert!(error.contains(&format!("'{entry}'")), "{error}");
            }
        }
        let two_flags = ["--backends", "a:1", "--backends", "a:1"];
        assert!(parse(&two_flags).is_err());
    }

    #[test]
    fn ports_must_differ() {
        let ports = |clients, http| {
            let flags = ["--port", clients, "--metrics-port", http];
            parse(&[&flags[..], &["--backends", "127.0.0.1:9100"]].concat())
        };
        for (clients, http) in [("9100", "9100"), ("9001", "9001")] {
            let error = ports(clients, http).expect_err(clients);
            assert!(error.contains("--port"), "{error}");
            assert!(error.contains("--metrics-port"), "{error}");
        }
        assert!(ports("9000", "9199").is_ok());
        // The system picks two that differ.
        assert!(ports("0", "0").is_ok());
    }

    #[test]
    fn numbers_are_accepted_exactly_within_their_range() {
        const DAY: u128 = 86_400;
        for (flag, min, max) in [
            ("--hang-timeout-secs", 1, DAY),
            ("--circuit-threshold", 1, u32::MAX.into()),
            ("--circuit-cooldown-secs", 1, DAY),
            ("--max-queue-depth", 1, 1_000_000),
            ("--queue-timeout-secs", 1, DAY),
            ("--max-streams-per-conn", 1, 64),
            ("--max-connections", 1, u32::MAX.into()),
            ("--max-retries", 0, u32::MAX.into()),
            ("--drain-timeout-ms", 0, 1000 * DAY),
            ("--connect-timeout-secs", 1, DAY),
            ("--client-buffer-bytes", 1, usize::MAX as u128),
            ("--shutdown-timeout-secs", 1, DAY),
        ] {
            let help = CliArgs::command().render_long_help().to_string();
            let help = help.split(&format!("      {flag} <")).nth(1).expect(flag);
            let help = help.split("\n      --").next().unwrap();
            let range = match max {
                _ if max >= u32::MAX.into() => format!("{min} or more"),
                _ if flag == "--drain-timeout-ms" => {
                    format!("0 (no waiting for the drain) to {max}")
                }
                _ => format!("{min} to {max}"),
            };
            let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(help.contains(&range), "{flag} {help}");

            let with = |n: u128| parse(&["--backends", "127.0.0.1:9100", flag, &n.to_string()]);
            for n in [min, max] {
                assert!(with(n).is_ok(), "{flag} {n}: {:?}", with(n));
            }
            for n in min.checked_sub(1).into_iter().chain([max + 1]) {
                let error = with(n).expect_err(&format!("{flag} {n}"));
                assert!(error.contains(flag), "{error}");
            }
        }
    }

    #[test]
    fn both_listeners_bind_where_told() {
        for (flags, ip) in [
            (&[][..], "0.0.0.0"),
            (&["--bind", "127.0.0.1"], "127.0.0.1"),
            (&["--bind", "::1"], "::1"),
        ] {
            let config = parse(&[&["--backends", "127.0.0.1:9100"], flags].concat()).unwrap();
            let bound = [config.listen_addr, config.metrics_addr].map(|a| a.ip().to_string());
            assert_eq!(bound, [ip, ip]);
        }
        let error = parse(&["--backends", "127.0.0.1:9100", "--bind", "localhost"]).unwrap_err();
        assert!(error.contains("--bind"), "{error}");
    }

    #[test]
    fn help_says_when_the_ports_may_be_equal() {
        let help = CliArgs::command().render_long_help().to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        let rule = "Must differ from --port unless both are 0";
        assert!(help.contains(rule), "{help}");
    }

    #[test]
    fn help_says_what_the_circuit_threshold_counts() {
        let help = CliArgs::command().render_long_help().to_string();
        let counted = "failed requests in a row that open a backend's circuit";
        assert!(help.to_lowercase().contains(counted), "{help}");
    }
}
