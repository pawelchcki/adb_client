use rand::RngExt;

#[cfg(test)]
mod tests;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    Result, RustADBError,
    message_devices::{
        adb_message_transport::ADBMessageTransport,
        adb_session::{ADBSession, SYNC_HEADER_SIZE},
        adb_transport_message::{
            ADBTransportMessage, AUTH_RSAPUBLICKEY, AUTH_SIGNATURE, AUTH_TOKEN, MAX_PAYLOAD_SIZE,
        },
        message_commands::{MessageCommand, MessageSubcommand},
        models::{ADBRsaKey, read_adb_private_key},
        utils::BinaryEncodable,
    },
    models::ADBLocalCommand,
};

/// How the host proves its identity when the device asks for authentication.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthPolicy {
    /// Sign the device's token, then offer the public key so the user can
    /// approve this host on the device. A missing key is replaced by a random one.
    #[default]
    OfferPublicKey,
    /// Only sign the device's token with the existing key. Never offer the
    /// public key, so the device shows no authorization dialog; a missing or
    /// untrusted key fails the connection instead.
    ExistingKeyOnly,
}

/// Generic structure representing an ADB device reachable over an [`ADBMessageTransport`].
/// Structure is totally agnostic over which transport is truly used.
#[derive(Debug)]
pub struct ADBMessageDevice<T: ADBMessageTransport> {
    transport: T,
    /// Maximum message payload size, negotiated with the device during the connection.
    max_payload_size: usize,
}

impl<T: ADBMessageTransport> ADBMessageDevice<T> {
    #[cfg(test)]
    pub(crate) fn new_with_auth_policy<P: AsRef<Path>>(
        transport: T,
        adb_private_key_path: P,
        policy: AuthPolicy,
    ) -> Result<Self> {
        Self::new_with_auth_policy_and_timeout(transport, adb_private_key_path, policy, None)
    }

    pub(crate) fn new_with_handshake_timeout<P: AsRef<Path>>(
        transport: T,
        adb_private_key_path: P,
        timeout: Option<Duration>,
    ) -> Result<Self> {
        Self::new_with_auth_policy_and_timeout(
            transport,
            adb_private_key_path,
            AuthPolicy::OfferPublicKey,
            timeout,
        )
    }

    pub(crate) fn new_with_auth_policy_and_timeout<P: AsRef<Path>>(
        mut transport: T,
        adb_private_key_path: P,
        policy: AuthPolicy,
        timeout: Option<Duration>,
    ) -> Result<Self> {
        let private_key = if let Some(private_key) = read_adb_private_key(&adb_private_key_path)? {
            private_key
        } else if policy == AuthPolicy::ExistingKeyOnly {
            return Err(RustADBError::ADBRequestFailed(format!(
                "No private key found at path {}",
                adb_private_key_path.as_ref().display()
            )));
        } else {
            log::warn!(
                "No private key found at path {}. Generating a new random.",
                adb_private_key_path.as_ref().display()
            );
            ADBRsaKey::new_random()?
        };

        let max_payload_size = match Self::connect(&mut transport, &private_key, policy, timeout) {
            Ok(max_payload_size) => max_payload_size,
            Err(e) => {
                // Best effort here
                let _ = transport.disconnect();
                return Err(e);
            }
        };

        Ok(Self {
            transport,
            max_payload_size,
        })
    }

    pub(crate) fn into_forwarder(self, timeouts: crate::ADBTimeouts) -> crate::ADBForwarder {
        let transport = self.transport.clone();
        let maximum = self.max_payload_size;
        crate::ADBForwarder::new(self, transport, maximum, timeouts)
    }

    pub(crate) const fn get_transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Send initial connect, and return the negotiated maximum payload size
    fn connect(
        transport: &mut T,
        private_key: &ADBRsaKey,
        policy: AuthPolicy,
        timeout: Option<Duration>,
    ) -> Result<usize> {
        let deadline = timeout
            .map(|duration| {
                Instant::now().checked_add(duration).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "handshake timeout is too large",
                    )
                })
            })
            .transpose()?;
        transport.connect()?;

        let message = ADBTransportMessage::try_new(
            MessageCommand::Cnxn,
            0x0100_0000,
            MAX_PAYLOAD_SIZE,
            format!("host::{}\0", env!("CARGO_PKG_NAME")).as_bytes(),
        )?;

        Self::write_handshake_message(transport, message, deadline)?;

        let message = Self::read_handshake_message(transport, deadline)?;

        // Check if a client is requesting a secure connection and upgrade it if necessary
        match message.header().command() {
            MessageCommand::Stls => {
                Self::write_handshake_message(
                    transport,
                    ADBTransportMessage::try_new(MessageCommand::Stls, 1, 0, &[])?,
                    deadline,
                )?;
                transport.upgrade_connection_with_deadline(deadline)?;
                log::debug!("Connection successfully upgraded from TCP to TLS");

                let message = Self::read_handshake_message(transport, deadline)?;
                Self::handle_connection(&message)
            }
            MessageCommand::Cnxn => {
                log::debug!("Unencrypted connection established");
                Self::handle_connection(&message)
            }
            MessageCommand::Auth => {
                log::debug!("Authentication required");
                Self::auth_handshake(transport, message, private_key, policy, deadline)
            }
            _ => Err(crate::RustADBError::WrongResponseReceived(
                message.header().command().to_string(),
                "CNXN, STLS or AUTH".to_string(),
            )),
        }
    }

    fn write_handshake_message(
        transport: &mut T,
        message: ADBTransportMessage,
        deadline: Option<Instant>,
    ) -> Result<()> {
        match deadline {
            Some(deadline) => {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|duration| !duration.is_zero())
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
                transport.write_message_with_timeout(message, remaining)
            }
            None => transport.write_message(message),
        }
    }

    /// Read the next handshake message (`CNXN`, `AUTH` or `STLS`).
    ///
    /// Stream messages (`OKAY`, `WRTE`, `CLSE`) can still be in flight from a previous connection that was not
    /// properly closed.
    fn read_handshake_message(
        transport: &mut T,
        deadline: Option<Instant>,
    ) -> Result<ADBTransportMessage> {
        loop {
            let message = match deadline {
                Some(deadline) => transport.read_message_with_deadline(deadline)?,
                None => transport.read_message_with_timeout(
                    crate::message_devices::adb_message_transport::DEFAULT_READ_TIMEOUT,
                )?,
            };

            match message.header().command() {
                MessageCommand::Okay | MessageCommand::Write | MessageCommand::Clse => {
                    log::debug!(
                        "discarding stale {} message received during handshake",
                        message.header().command()
                    );
                }
                _ => return Ok(message),
            }
        }
    }

    /// Authenticate with `private_key`, and return the negotiated maximum payload size
    fn auth_handshake(
        transport: &mut T,
        message: ADBTransportMessage,
        private_key: &ADBRsaKey,
        policy: AuthPolicy,
        deadline: Option<Instant>,
    ) -> Result<usize> {
        // At this point, we should have received an AUTH message with arg0 == 1
        let auth_message = match message.header().arg0() {
            AUTH_TOKEN => message,
            v => {
                return Err(RustADBError::ADBRequestFailed(format!(
                    "Received AUTH message with type != 1 ({v})"
                )));
            }
        };

        let sign = private_key.sign(auth_message.into_payload())?;

        let message = ADBTransportMessage::try_new(MessageCommand::Auth, AUTH_SIGNATURE, 0, &sign)?;

        Self::write_handshake_message(transport, message, deadline)?;

        let received_response = Self::read_handshake_message(transport, deadline)?;

        if received_response.header().command() == MessageCommand::Cnxn {
            log::info!("Authentication OK");
            return Self::handle_connection(&received_response);
        }

        if policy == AuthPolicy::ExistingKeyOnly {
            return Err(RustADBError::ADBRequestFailed(
                "The device did not accept the existing key; authorization was not requested"
                    .into(),
            ));
        }

        let mut pubkey = private_key.android_pubkey_encode()?.into_bytes();
        pubkey.push(b'\0');

        let message =
            ADBTransportMessage::try_new(MessageCommand::Auth, AUTH_RSAPUBLICKEY, 0, &pubkey)?;

        Self::write_handshake_message(transport, message, deadline)?;

        let response = Self::read_handshake_message(transport, deadline)?;

        log::info!("Authentication OK");
        Self::handle_connection(&response)
    }

    /// Handle the `CNXN` message ending the connection handshake, and return the negotiated maximum payload size.
    fn handle_connection(message: &ADBTransportMessage) -> Result<usize> {
        message.assert_command(MessageCommand::Cnxn)?;

        // The device answers with the minimum between our maximum payload size and its own
        let max_payload = message.header().arg1().min(MAX_PAYLOAD_SIZE) as usize;
        if max_payload <= SYNC_HEADER_SIZE {
            return Err(RustADBError::ADBRequestFailed(format!(
                "maximum payload size {max_payload} cannot hold sync data"
            )));
        }
        log::debug!(
            "device info {}, maximum payload size {max_payload}",
            String::from_utf8_lossy(message.payload()),
        );

        Ok(max_payload)
    }

    pub(crate) fn open_synchronization_session(&mut self) -> Result<ADBSession<T>> {
        self.open_session(&ADBLocalCommand::Sync)
    }

    /// Open a new ADB session with the given local command.
    pub(crate) fn open_session(&mut self, cmd: &ADBLocalCommand) -> Result<ADBSession<T>> {
        let mut rng = rand::rng();
        let local_id: u32 = rng.random_range(1..=u32::MAX);

        // adbd used to expect a null-terminated string.
        // keep doing so to maintain compatibility with older versions.
        // https://cs.android.com/android/platform/superproject/+/android-latest-release:packages/modules/adb/sockets.cpp;l=560?q=sockets.cpp
        let mut destination = cmd.to_string().into_bytes();
        if !destination.ends_with(&[0]) {
            destination.push(0);
        }

        let message = ADBTransportMessage::try_new(
            MessageCommand::Open,
            local_id, // Our 'local-id'
            0,
            &destination,
        )?;
        self.transport.write_message(message)?;

        loop {
            let response = self.transport.read_message()?;
            match response.header().command() {
                MessageCommand::Okay | MessageCommand::Write | MessageCommand::Clse => {
                    if response.header().arg1() != local_id {
                        // These frames belonged to a stream that was already closed.
                        continue;
                    }
                }
                command => {
                    return Err(RustADBError::ADBRequestFailed(format!(
                        "Open session failed: unexpected {command}"
                    )));
                }
            }
            match response.header().command() {
                MessageCommand::Okay if response.header().arg0() != 0 => {
                    return Ok(ADBSession::new(
                        self.transport.clone(),
                        local_id,
                        response.header().arg0(),
                        self.max_payload_size,
                    ));
                }
                command => {
                    return Err(RustADBError::ADBRequestFailed(format!(
                        "Open session failed: invalid {command} for local_id {local_id}"
                    )));
                }
            }
        }
    }

    pub(crate) fn end_transaction(session: &mut ADBSession<T>) -> Result<()> {
        let quit_buffer = MessageSubcommand::Quit.with_arg(0u32);
        session.send_and_expect_okay(ADBTransportMessage::try_new(
            MessageCommand::Write,
            session.local_id(),
            session.remote_id(),
            &quit_buffer.encode(),
        )?)?;

        session
            .read_session_message()?
            .assert_command(MessageCommand::Clse)?;
        Ok(())
    }
}

impl<T: ADBMessageTransport> Drop for ADBMessageDevice<T> {
    fn drop(&mut self) {
        // Best effort here
        let _ = self.get_transport_mut().disconnect();
    }
}
