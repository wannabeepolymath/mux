use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "tts-multiplexer", about = "Chaos-resilient TTS streaming multiplexer")]
pub struct CliArgs {
    /// Port to listen on for client WebSocket connections
    #[arg(long, default_value = "9000")]
    pub port: u16,

    /// Port for health/metrics HTTP server
    #[arg(long, default_value = "9001")]
    pub metrics_port: u16,

    /// Backend addresses (host:port), comma-separated
    #[arg(long, value_delimiter = ',', required = true)]
    pub backends: Vec<String>,

    /// Hang detection timeout in seconds
    #[arg(long, default_value = "5")]
    pub hang_timeout_secs: u64,

    /// Circuit breaker consecutive failure threshold
    #[arg(long, default_value = "3")]
    pub circuit_threshold: u32,

    /// Circuit breaker cooldown in seconds
    #[arg(long, default_value = "30")]
    pub circuit_cooldown_secs: u64,

    /// Max global queue depth
    #[arg(long, default_value = "64")]
    pub max_queue_depth: usize,

    /// Longest time in seconds that a request may wait in the queue for a
    /// backend. After that it ends with an error. A retry waits anew.
    #[arg(long, default_value = "30")]
    pub queue_timeout_secs: u64,

    /// Max concurrent streams per client connection
    #[arg(long, default_value = "4")]
    pub max_streams_per_conn: usize,

    /// Max simultaneous client connections. One accepted beyond that is closed
    /// at once, before the WebSocket handshake.
    #[arg(long, default_value = "1024", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_connections: u32,

    /// Max retry attempts per request (so total attempts = 1 + max_retries)
    #[arg(long, default_value = "3")]
    pub max_retries: u32,

    /// Connection drain timeout in ms. Bounded read-to-EOF window after
    /// the terminal frame so the multiplexer ends as the passive TCP closer.
    #[arg(long, default_value = "100")]
    pub drain_timeout_ms: u64,

    /// Connect timeout in seconds for backend WebSocket handshake.
    #[arg(long, default_value = "3")]
    pub connect_timeout_secs: u64,

    /// Per-stream client-egress buffer size in bytes (drop-oldest at cap).
    #[arg(long, default_value = "262144")]
    pub client_buffer_bytes: usize,

    /// Maximum time to wait for in-flight streams during graceful shutdown.
    /// After this, in-flight streams are force-cancelled and the process exits.
    #[arg(long, default_value = "30")]
    pub shutdown_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen_addr: SocketAddr,
    pub metrics_addr: SocketAddr,
    pub backend_addrs: Vec<SocketAddr>,
    pub hang_timeout: Duration,
    pub circuit_threshold: u32,
    pub circuit_cooldown: Duration,
    pub max_queue_depth: usize,
    pub queue_timeout: Duration,
    pub max_streams_per_conn: usize,
    pub max_connections: usize,
    pub max_retries: u32,
    pub drain_timeout: Duration,
    pub connect_timeout: Duration,
    pub client_buffer_bytes: usize,
    pub shutdown_timeout: Duration,
}

impl Config {
    pub fn from_cli(args: CliArgs) -> Result<Self, String> {
        let backend_addrs: Result<Vec<SocketAddr>, _> = args
            .backends
            .iter()
            .map(|s| {
                s.parse::<SocketAddr>()
                    .map_err(|e| format!("invalid backend address '{}': {}", s, e))
            })
            .collect();

        Ok(Self {
            listen_addr: SocketAddr::from(([0, 0, 0, 0], args.port)),
            metrics_addr: SocketAddr::from(([0, 0, 0, 0], args.metrics_port)),
            backend_addrs: backend_addrs?,
            hang_timeout: Duration::from_secs(args.hang_timeout_secs),
            circuit_threshold: args.circuit_threshold,
            circuit_cooldown: Duration::from_secs(args.circuit_cooldown_secs),
            max_queue_depth: args.max_queue_depth,
            queue_timeout: Duration::from_secs(args.queue_timeout_secs),
            max_streams_per_conn: args.max_streams_per_conn,
            max_connections: args.max_connections as usize,
            max_retries: args.max_retries,
            drain_timeout: Duration::from_millis(args.drain_timeout_ms),
            connect_timeout: Duration::from_secs(args.connect_timeout_secs),
            client_buffer_bytes: args.client_buffer_bytes,
            shutdown_timeout: Duration::from_secs(args.shutdown_timeout_secs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_timeout_is_30_s_unless_set() {
        for (flags, secs) in [(&[][..], 30), (&["--queue-timeout-secs", "7"], 7)] {
            let required = ["tts-multiplexer", "--backends", "127.0.0.1:9100"];
            let args = CliArgs::parse_from(required.iter().chain(flags));
            let config = Config::from_cli(args).unwrap();
            assert_eq!(config.queue_timeout, Duration::from_secs(secs));
        }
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
}
