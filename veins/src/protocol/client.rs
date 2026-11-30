use std::path::Path;

use crate::crypto;
use crate::error::{Error, Result};
use crate::object::id::{Id, object_id};
use crate::store::reader::Store;
use crate::store::writer::Writer;
use crate::time;

use super::messages::{self, RefInfo, UpdateRef};
use super::wire::{self, Stream};

pub struct Client {
    stream: Stream,
    pub role: u8,
    pub authenticated: bool,
    pub fingerprint: Vec<u8>,
    pub error: String,
    /// Fingerprint captured when `autopin` trusted the server certificate on
    /// first use; the caller persists it as the remote's TLS pin.
    pub observed_pin: Option<String>,
}

impl Client {
    pub fn connect(
        url: &str,
        key_name: &str,
        repo_name: &str,
        pin: &str,
        autopin: bool,
    ) -> Result<Self> {
        let parsed = messages::parse_url(url).ok_or_else(|| Error::new("invalid remote URL"))?;
        let mut observed_pin = None;
        let stream = if parsed.ssh {
            let remote = [
                "vn".to_string(),
                "serve".to_string(),
                "-stdio".to_string(),
                parsed.path.clone(),
            ]
            .iter()
            .map(|part| crate::core::shell_quote_arg(part))
            .collect::<Vec<_>>()
            .join(" ");
            let mut arguments = Vec::new();
            if parsed.port != 22 {
                arguments.push("-p".to_string());
                arguments.push(parsed.port.to_string());
            }
            arguments.push(parsed.host.clone());
            arguments.push(remote);
            Stream::spawn_program("ssh", &arguments)
                .map_err(|_| Error::new("cannot start the SSH transport"))?
        } else if parsed.tls {
            let (stream, observed) = super::tls::connect(&parsed.host, parsed.port, pin, autopin)?;
            observed_pin = observed;
            stream
        } else {
            Stream::spawn(&[
                "serve".to_string(),
                "-stdio".to_string(),
                parsed.path.clone(),
            ])?
        };
        let binding = stream.binding().to_vec();
        let mut client = Self {
            stream,
            role: 0,
            authenticated: false,
            fingerprint: Vec::new(),
            error: String::new(),
            observed_pin,
        };
        let nonce = crypto::secure_random(32);
        if nonce.len() != 32 {
            return Err(Error::new("cannot generate a secure nonce"));
        }
        let hello = messages::Hello {
            min_version: messages::PROTOCOL_VERSION,
            max_version: messages::PROTOCOL_VERSION,
            capabilities: vec![
                "zstd-records".to_string(),
                "lazy-chunks".to_string(),
                "push".to_string(),
                "auth-ed25519".to_string(),
            ],
            repo: repo_name.to_string(),
            client_nonce: nonce.clone(),
        };
        if !client
            .stream
            .write_frame(wire::kind::HELLO, 1, &messages::encode_hello(&hello))
        {
            return Err(Error::new(
                "connection closed during the protocol handshake",
            ));
        }
        let frame = client
            .stream
            .read_frame()
            .ok_or_else(|| Error::new("server rejected the protocol handshake"))?;
        if frame.kind != wire::kind::HELLO_OK {
            return Err(Error::new("server rejected the protocol handshake"));
        }
        let hello_ok = messages::decode_hello_ok(&frame.payload)
            .ok_or_else(|| Error::new("server sent an invalid protocol handshake"))?;
        let selected = if key_name.is_empty() && hello_ok.auth_required != 0 {
            "default"
        } else {
            key_name
        };
        if !selected.is_empty()
            && let Some(key) = crypto::load_key(selected)
        {
            let message = messages::auth_message(
                hello_ok.version,
                repo_name,
                &hello_ok.server_nonce,
                &hello.client_nonce,
                &binding,
            );
            if let Some(signature) = crypto::ed25519_sign(&key.seed, &message) {
                let auth = messages::Auth {
                    public_key: key.public_key.to_vec(),
                    signature: signature.to_vec(),
                };
                if client
                    .stream
                    .write_frame(wire::kind::AUTH, 2, &messages::encode_auth(&auth))
                {
                    if let Some(reply) = client.stream.read_frame()
                        && reply.kind == wire::kind::AUTH_OK
                        && let Some(ok) = messages::decode_auth_ok(&reply.payload)
                    {
                        client.role = ok.role;
                        client.authenticated = true;
                        client.fingerprint = ok.fingerprint;
                    }
                }
            }
        }
        if hello_ok.auth_required != 0 && !client.authenticated {
            return Err(Error::new(if selected.is_empty() {
                "authentication required but no key is configured"
            } else {
                "authentication failed: the key is missing or not authorized"
            }));
        }
        Ok(client)
    }

    fn request(&mut self, kind: u8, payload: &[u8]) -> Result<wire::Frame> {
        let request_id = (time::now_millis() & 0x7fff_ffff) as u32;
        if !self.stream.write_frame(kind, request_id, payload) {
            return Err(Error::new("connection closed while sending request"));
        }
        let frame = self
            .stream
            .read_frame()
            .ok_or_else(|| Error::new("connection closed while waiting for server response"))?;
        if frame.kind == wire::kind::ERROR {
            let code = wire::read_error(&frame.payload);
            let message = wire::error_message(&frame.payload);
            let mut text = format!("server error: {}", wire::error_code_name(code));
            if !message.is_empty() {
                text.push_str(": ");
                text.push_str(&message);
            }
            self.error = text.clone();
            return Err(Error::new(text));
        }
        Ok(frame)
    }

    pub fn list_refs(&mut self) -> Result<Vec<RefInfo>> {
        let frame = self.request(wire::kind::LIST_REFS, &[])?;
        if frame.kind != wire::kind::REFS {
            return Err(Error::new("unexpected response to ref listing"));
        }
        messages::decode_refs(&frame.payload).ok_or_else(|| Error::new("invalid ref listing"))
    }

    pub fn negotiate(&mut self, wants: &[Id], haves: &[Id]) -> Result<()> {
        let frame = self.request(
            wire::kind::NEGOTIATE,
            &messages::encode_negotiate(wants, haves),
        )?;
        if frame.kind != wire::kind::NEGOTIATE_OK {
            return Err(Error::new("unexpected response to negotiation"));
        }
        Ok(())
    }

    fn receive_stream(&mut self, repo: &Path) -> Result<()> {
        let mut hasher = blake3::Hasher::new();
        let mut writer = Writer::default();
        loop {
            let frame = self
                .stream
                .read_frame()
                .ok_or_else(|| Error::new("connection closed while receiving data"))?;
            if frame.kind == wire::kind::END {
                let digest = hasher.finalize();
                if frame.payload.as_slice() != digest.as_bytes() {
                    return Err(Error::new("server sent a corrupt transfer checksum"));
                }
                break;
            }
            if frame.kind == wire::kind::ERROR {
                let code = wire::read_error(&frame.payload);
                let message = wire::error_message(&frame.payload);
                return Err(Error::new(format!(
                    "server error: {}: {message}",
                    wire::error_code_name(code)
                )));
            }
            if frame.kind != wire::kind::RECORDS {
                return Err(Error::new("unexpected message while receiving data"));
            }
            hasher.update(&frame.payload);
            let record = wire::parse_record(&frame.payload)
                .ok_or_else(|| Error::new("invalid transfer record"))?;
            if object_id(record.kind, &record.body) != record.id {
                return Err(Error::new("transfer record hash mismatch"));
            }
            writer.add_known(record.kind, record.id, record.body);
        }
        if writer.finish(repo) != 0 {
            return Err(Error::new("cannot write incoming objects to the store"));
        }
        Ok(())
    }

    pub fn fetch_skeleton(&mut self, repo: &Path, wants: &[Id]) -> Result<()> {
        let request_id = (time::now_millis() & 0x7fff_ffff) as u32;
        if !self.stream.write_frame(
            wire::kind::FETCH_SKELETON,
            request_id,
            &messages::encode_ids(wants),
        ) {
            return Err(Error::new("connection closed while requesting objects"));
        }
        self.receive_stream(repo)
    }

    pub fn get_chunks(&mut self, repo: &Path, ids: &[Id]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let request_id = (time::now_millis() & 0x7fff_ffff) as u32;
        if !self.stream.write_frame(
            wire::kind::GET_CHUNKS,
            request_id,
            &messages::encode_ids(ids),
        ) {
            return Err(Error::new("connection closed while requesting chunks"));
        }
        self.receive_stream(repo)
    }

    pub fn have_query(&mut self, ids: &[Id]) -> Result<Vec<u8>> {
        let frame = self.request(wire::kind::HAVE_QUERY, &messages::encode_ids(ids))?;
        if frame.kind != wire::kind::HAVE_BITMAP {
            return Err(Error::new("unexpected response to object query"));
        }
        messages::decode_bitmap(&frame.payload).ok_or_else(|| Error::new("invalid bitmap"))
    }

    pub fn push_objects(
        &mut self,
        store: &mut Store,
        ids: &[Id],
        progress: Option<&crate::core::Progress>,
    ) -> Result<()> {
        let request_id = (time::now_millis() & 0x7fff_ffff) as u32;
        if !self
            .stream
            .write_frame(wire::kind::PUT_RECORDS, request_id, &[])
        {
            return Err(Error::new("connection closed while starting push"));
        }
        let mut hasher = blake3::Hasher::new();
        if let Some(progress) = progress {
            progress.update(0, true);
        }
        for id in ids {
            let location = store
                .find(*id)
                .ok_or_else(|| Error::new(format!("local object is missing: {}", id.to_hex())))?;
            let body = store.get(location)?;
            let record = wire::make_record(*id, location.kind, &body);
            hasher.update(&record);
            if !self
                .stream
                .write_frame_buffered(wire::kind::RECORDS, request_id, &record)
            {
                return Err(Error::new("connection closed while sending object"));
            }
            if let Some(progress) = progress {
                progress.advance(1);
            }
        }
        let digest = hasher.finalize();
        // The END frame flushes everything queued above before the server acks.
        if !self
            .stream
            .write_frame(wire::kind::END, request_id, digest.as_bytes())
        {
            return Err(Error::new("connection closed while finishing push"));
        }
        let ack = self
            .stream
            .read_frame()
            .ok_or_else(|| Error::new("server closed the connection before acknowledging"))?;
        if ack.kind == wire::kind::END {
            return Ok(());
        }
        Err(Error::new("push was rejected"))
    }

    pub fn update_refs(&mut self, updates: &[UpdateRef]) -> Result<()> {
        let frame = self.request(
            wire::kind::UPDATE_REFS,
            &messages::encode_update_refs(updates),
        )?;
        if frame.kind != wire::kind::UPDATE_REFS_OK {
            return Err(Error::new("unexpected response to ref update"));
        }
        Ok(())
    }

    pub fn whoami(&mut self) -> Result<(u8, Vec<u8>)> {
        let frame = self.request(wire::kind::WHOAMI, &[])?;
        if frame.kind != wire::kind::WHOAMI_OK {
            return Err(Error::new("unexpected response to whoami"));
        }
        let mut reader = crate::encoding::Reader::new(&frame.payload);
        let role = reader.u8()?;
        let fingerprint = reader.bytes(64)?.to_vec();
        Ok((role, fingerprint))
    }

    pub fn has_connection(&self) -> bool {
        true
    }
}

pub fn same_id(left: Id, right: Id) -> bool {
    left == right
}
