use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

#[derive(Clone)]
pub struct Config {
    /// DTLS configuration. Must be set before serving.
    ///
    /// Build with `dimpl::Config::builder()` and wrap in `Arc`.
    /// When using `serve_with_credential_store()`, this is built automatically
    /// from the credential store.
    pub dimpl_cfg: Option<Arc<dimpl::Config>>,

    /// PSK identity hint sent by the server during handshake.
    /// Used when building dimpl config from a credential store.
    pub psk_identity_hint: Option<Vec<u8>>,

    /// Timeout in seconds
    pub timeout: u64,

    /// Buffer size for incoming messages (default: 8192 bytes)
    /// Security: Limited to prevent memory exhaustion attacks
    pub buffer_size: usize,

    /// Optional initial client store (identity -> PSK) for dynamic client management
    pub initial_clients: Option<std::collections::HashMap<String, Vec<u8>>>,

    /// Buffer size for client management commands (only used if initial_clients is Some)
    pub client_command_buffer: usize,

    /// Maximum total CoAP message size for block-wise transfer (RFC 7959).
    /// Messages larger than this are automatically fragmented.
    /// Default: 1152 bytes (RFC 7252).
    pub max_message_size: usize,

    /// Cache expiry duration for block-wise transfer state.
    /// Default: 120 seconds.
    pub block_cache_expiry: Duration,

    /// Maximum number of observer registrations per device.
    /// Prevents memory exhaustion from a single device registering unlimited observers.
    /// Default: 100.
    pub max_observers_per_device: usize,

    /// Maximum number of concurrent authenticated connections.
    /// Prevents DoS attacks using many unique device identities.
    /// Default: 1000.
    pub max_connections: usize,

    /// Maximum wall-clock duration allowed for a cookie-verified DTLS handshake
    /// to complete authentication before the half-open task is terminated.
    /// Default: 10 seconds.
    pub handshake_timeout: Duration,

    /// Maximum number of concurrent cookie-verified handshakes awaiting
    /// completion. Tracked separately from `max_connections` so half-open
    /// handshakes cannot starve established sessions.
    /// Default: 512.
    pub max_pending_handshakes: usize,

    /// Maximum number of concurrent pending handshakes allowed from a single
    /// canonical source IP address.
    /// Default: 16.
    pub max_pending_handshakes_per_ip: usize,

    /// Minimum interval between reconnection attempts from the same identity.
    /// Rapid reconnections within this window are rate-limited.
    /// Default: 5 seconds.
    pub min_reconnect_interval: Duration,

    /// Maximum reconnection attempts before blocking an identity.
    /// Default: 10.
    pub max_reconnect_attempts: usize,

    /// Maximum duration a DTLS session may remain active before the server
    /// forces a reconnect. Mitigates DTLS 1.2 key wear-out on long-lived
    /// or high-frequency connections — DTLS 1.2 has no key update mechanism,
    /// so the only way to rotate key material is to tear down and re-establish
    /// the session. The client is expected to reconnect automatically.
    /// Default: `None` (no limit).
    pub max_session_lifetime: Option<Duration>,

    /// RFC 7252 §4.8.2 MAX_LATENCY: maximum time a datagram is expected to take from the
    /// start of its transmission to the completion of its reception.
    /// Default: 100 seconds.
    pub max_latency: Duration,

    /// RFC 7252 §4.8 ACK_TIMEOUT: base retransmission timeout for Confirmable messages.
    /// The actual initial timeout is randomized between `ack_timeout` and
    /// `ack_timeout * ack_random_factor`.
    /// Default: 2 seconds.
    pub ack_timeout: Duration,

    /// RFC 7252 §4.8 ACK_RANDOM_FACTOR: randomization factor for initial retransmission
    /// timeout. Must be >= 1.0.
    /// Default: 1.5.
    pub ack_random_factor: f64,

    /// RFC 7252 §4.8 MAX_RETRANSMIT: maximum number of retransmissions for a
    /// Confirmable message before giving up.
    /// Default: 4.
    pub max_retransmit: u32,

    /// Connection ID length in bytes for DTLS CID (RFC 9146).
    /// When set, the server generates a unique random CID of this length for
    /// each connection and passes it to dimpl via `with_connection_id()`.
    /// Enables seamless connection migration when a client's IP:port changes
    /// (NAT rebinding, network handoff). Must be 1..=255.
    /// Default: `None` (CID disabled).
    pub cid_length: Option<usize>,

    /// Optional shutdown signal. When the sender is dropped or a value is sent,
    /// the server stops accepting new connections and exits gracefully.
    /// Default: `None` (server runs until the process is killed).
    pub shutdown: Option<watch::Receiver<()>>,
}

#[derive(Debug, PartialEq)]
pub enum ConfigError {
    InvalidBufferSize { size: usize, min: usize, max: usize },
    InvalidTimeout(u64),
    InvalidHandshakeTimeout(Duration),
    InvalidCidLength(usize),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::InvalidBufferSize { size, min, max } => {
                write!(
                    f,
                    "Invalid buffer size: {} (must be between {} and {})",
                    size, min, max
                )
            }
            ConfigError::InvalidTimeout(timeout) => {
                write!(f, "Invalid timeout: {} (must be > 0)", timeout)
            }
            ConfigError::InvalidHandshakeTimeout(timeout) => {
                write!(f, "Invalid handshake timeout: {:?} (must be > 0)", timeout)
            }
            ConfigError::InvalidCidLength(len) => {
                write!(f, "Invalid CID length: {} (must be 1..=255)", len)
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Minimum allowed buffer size (512 bytes)
    pub const MIN_BUFFER_SIZE: usize = 512;
    /// Maximum allowed buffer size (64KB) to prevent memory exhaustion
    pub const MAX_BUFFER_SIZE: usize = 65536;
    /// Default buffer size (8KB)
    pub const DEFAULT_BUFFER_SIZE: usize = 8192;

    /// Get the current buffer size
    pub fn buffer_size(&self) -> usize {
        self.buffer_size
    }

    /// Set buffer size with validation
    pub fn set_buffer_size(&mut self, size: usize) -> Result<(), ConfigError> {
        if !(Self::MIN_BUFFER_SIZE..=Self::MAX_BUFFER_SIZE).contains(&size) {
            return Err(ConfigError::InvalidBufferSize {
                size,
                min: Self::MIN_BUFFER_SIZE,
                max: Self::MAX_BUFFER_SIZE,
            });
        }
        self.buffer_size = size;
        Ok(())
    }

    /// Set timeout with validation
    pub fn set_timeout(&mut self, timeout: u64) -> Result<(), ConfigError> {
        if timeout == 0 {
            return Err(ConfigError::InvalidTimeout(timeout));
        }
        self.timeout = timeout;
        Ok(())
    }

    /// Enable client management with initial clients
    pub fn with_client_management(
        mut self,
        initial_clients: std::collections::HashMap<String, Vec<u8>>,
    ) -> Self {
        self.initial_clients = Some(initial_clients);
        self
    }

    /// Set client command buffer size
    pub fn set_client_command_buffer(&mut self, size: usize) {
        self.client_command_buffer = size;
    }

    /// Check if client management is enabled
    pub fn has_client_management(&self) -> bool {
        self.initial_clients.is_some()
    }

    /// Set the maximum total CoAP message size for block-wise transfer.
    pub fn set_max_message_size(&mut self, size: usize) {
        self.max_message_size = size;
    }

    /// Set the cache expiry duration for block-wise transfer state.
    pub fn set_block_cache_expiry(&mut self, duration: Duration) {
        self.block_cache_expiry = duration;
    }

    /// Set the maximum number of observer registrations per device.
    pub fn set_max_observers_per_device(&mut self, max: usize) {
        self.max_observers_per_device = max;
    }

    /// Set the maximum number of concurrent connections.
    pub fn set_max_connections(&mut self, max: usize) {
        self.max_connections = max;
    }

    /// Set the maximum duration allowed for a cookie-verified DTLS handshake.
    pub fn set_handshake_timeout(&mut self, timeout: Duration) -> Result<(), ConfigError> {
        if timeout.is_zero() {
            return Err(ConfigError::InvalidHandshakeTimeout(timeout));
        }
        self.handshake_timeout = timeout;
        Ok(())
    }

    /// Set the maximum number of concurrent pending handshakes.
    pub fn set_max_pending_handshakes(&mut self, max: usize) {
        self.max_pending_handshakes = max;
    }

    /// Set the maximum number of concurrent pending handshakes per canonical IP.
    pub fn set_max_pending_handshakes_per_ip(&mut self, max: usize) {
        self.max_pending_handshakes_per_ip = max;
    }

    /// Set the minimum interval between reconnection attempts.
    pub fn set_min_reconnect_interval(&mut self, interval: Duration) {
        self.min_reconnect_interval = interval;
    }

    /// Set the maximum number of reconnection attempts before blocking.
    pub fn set_max_reconnect_attempts(&mut self, max: usize) {
        self.max_reconnect_attempts = max;
    }

    /// Set the maximum DTLS session lifetime.
    ///
    /// After this duration, the server will disconnect the client, forcing
    /// a fresh DTLS handshake with new key material. This mitigates key
    /// wear-out in DTLS 1.2 which has no rekeying mechanism.
    pub fn set_max_session_lifetime(&mut self, lifetime: Duration) {
        self.max_session_lifetime = Some(lifetime);
    }

    /// Set a shutdown signal receiver for graceful shutdown.
    ///
    /// When the corresponding [`watch::Sender`] sends a value or is dropped,
    /// the server will stop accepting new connections and exit.
    pub fn set_shutdown(&mut self, rx: watch::Receiver<()>) {
        self.shutdown = Some(rx);
    }

    /// Set the ACK timeout for Confirmable message retransmission.
    pub fn set_ack_timeout(&mut self, timeout: Duration) {
        self.ack_timeout = timeout;
    }

    /// Set the ACK random factor. Must be >= 1.0.
    pub fn set_ack_random_factor(&mut self, factor: f64) {
        self.ack_random_factor = factor.max(1.0);
    }

    /// Set the maximum number of retransmissions for Confirmable messages.
    pub fn set_max_retransmit(&mut self, max: u32) {
        self.max_retransmit = max;
    }

    /// Set MAX_LATENCY (RFC 7252 §4.8.2).
    pub fn set_max_latency(&mut self, latency: Duration) {
        self.max_latency = latency;
    }

    /// Set the Connection ID length for DTLS CID (RFC 9146).
    ///
    /// When set, each new connection gets a random CID of this length.
    /// CID-bearing records allow the server to route packets to the correct
    /// DTLS session even after the client's IP:port changes.
    pub fn set_cid_length(&mut self, len: usize) -> Result<(), ConfigError> {
        if !(1..=255).contains(&len) {
            return Err(ConfigError::InvalidCidLength(len));
        }
        self.cid_length = Some(len);
        Ok(())
    }

    /// RFC 7252 §4.8.2 EXCHANGE_LIFETIME: time from first transmission of a
    /// CON message to when the message ID can be safely reused.
    pub fn exchange_lifetime(&self) -> Duration {
        // RFC 7252 §4.8.2:
        // MAX_TRANSMIT_SPAN = ACK_TIMEOUT * ((2 ** MAX_RETRANSMIT) - 1) * ACK_RANDOM_FACTOR
        // EXCHANGE_LIFETIME = MAX_TRANSMIT_SPAN + 2 * MAX_LATENCY + PROCESSING_DELAY
        // PROCESSING_DELAY = ACK_TIMEOUT
        // With defaults: 2 * 15 * 1.5 + 2 * 100 + 2 = 45 + 200 + 2 = 247s
        let max_transmit_span = self
            .ack_timeout
            .mul_f64(((1u64 << self.max_retransmit) - 1) as f64 * self.ack_random_factor);
        max_transmit_span + 2 * self.max_latency + self.ack_timeout
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dimpl_cfg: None,
            psk_identity_hint: None,
            timeout: 60,
            buffer_size: Self::DEFAULT_BUFFER_SIZE,
            initial_clients: None,
            client_command_buffer: 1000,
            max_message_size: 1152,
            block_cache_expiry: Duration::from_secs(120),
            max_observers_per_device: 100,
            max_connections: 1000,
            handshake_timeout: Duration::from_secs(10),
            max_pending_handshakes: 512,
            max_pending_handshakes_per_ip: 16,
            min_reconnect_interval: Duration::from_secs(5),
            max_reconnect_attempts: 10,
            max_session_lifetime: None,
            max_latency: Duration::from_secs(100),
            ack_timeout: Duration::from_secs(2),
            ack_random_factor: 1.5,
            max_retransmit: 4,
            cid_length: None,
            shutdown: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_default() {
        let config = Config::default();
        assert_eq!(config.timeout, 60);
        assert_eq!(config.buffer_size(), Config::DEFAULT_BUFFER_SIZE);
        assert!(config.dimpl_cfg.is_none());
        assert!(config.max_session_lifetime.is_none());
    }

    #[test]
    fn test_max_session_lifetime_setter() {
        let mut config = Config::default();
        config.set_max_session_lifetime(Duration::from_secs(3600));
        assert_eq!(config.max_session_lifetime, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn test_buffer_size_validation() {
        let mut config = Config::default();

        // Valid size
        assert!(config.set_buffer_size(1024).is_ok());
        assert_eq!(config.buffer_size(), 1024);

        // Too small
        assert_eq!(
            config.set_buffer_size(256),
            Err(ConfigError::InvalidBufferSize {
                size: 256,
                min: 512,
                max: 65536
            })
        );

        // Too large
        assert_eq!(
            config.set_buffer_size(100000),
            Err(ConfigError::InvalidBufferSize {
                size: 100000,
                min: 512,
                max: 65536
            })
        );
    }

    #[test]
    fn test_exchange_lifetime_default() {
        let config = Config::default();
        let lifetime = config.exchange_lifetime();
        // RFC 7252 §4.8.2: with defaults should be ~247s
        // MAX_TRANSMIT_SPAN = 2 * 15 * 1.5 = 45s
        // EXCHANGE_LIFETIME = 45 + 2*100 + 2 = 247s
        assert_eq!(lifetime, Duration::from_secs(247));
    }

    #[test]
    fn test_timeout_validation() {
        let mut config = Config::default();

        // Valid timeout
        assert!(config.set_timeout(30).is_ok());
        assert_eq!(config.timeout, 30);

        // Invalid timeout
        assert_eq!(config.set_timeout(0), Err(ConfigError::InvalidTimeout(0)));
    }

    #[test]
    fn test_cid_length_validation() {
        let mut config = Config::default();
        assert!(config.cid_length.is_none());

        assert!(config.set_cid_length(8).is_ok());
        assert_eq!(config.cid_length, Some(8));

        assert!(config.set_cid_length(1).is_ok());
        assert!(config.set_cid_length(255).is_ok());

        assert_eq!(
            config.set_cid_length(0),
            Err(ConfigError::InvalidCidLength(0))
        );
        assert_eq!(
            config.set_cid_length(256),
            Err(ConfigError::InvalidCidLength(256))
        );
    }
}
