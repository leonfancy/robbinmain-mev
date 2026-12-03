use anyhow::{Context, bail};
use base64::Engine;
use flate2::{Decompress, FlushDecompress};
use rand::RngCore;
use rustls::pki_types::ServerName;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use url::Url;

/// Pure async TLS WebSocket client implementing RFC 7692 `permessage-deflate`
/// required by Robinhood Chain's Nitro `arb-relay` Sequencer Feed.
pub struct DeflateWsClient {
    stream: TlsStream<TcpStream>,
    buf: Vec<u8>,
    no_context_takeover: bool,
    decompressor: Decompress,
}

impl DeflateWsClient {
    pub async fn connect(ws_url: &str, chain_id: u64) -> anyhow::Result<Self> {
        let parsed = Url::parse(ws_url).context("invalid feed ws url")?;
        let host = parsed.host_str().context("missing host")?.to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let path = if parsed.path().is_empty() { "/" } else { parsed.path() };

        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .with_context(|| format!("TCP connect to {host}:{port} failed"))?;
        tcp.set_nodelay(true)?;

        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();

        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(host.clone())?;
        let mut tls = connector.connect(server_name, tcp).await?;

        let mut key_bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut key_bytes);
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);

        let handshake = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Extensions: permessage-deflate; client_no_context_takeover; server_no_context_takeover\r\n\
             Arbitrum-Feed-Client-Version: 2\r\n\
             Arbitrum-Chain-Id: {chain_id}\r\n\r\n"
        );
        tls.write_all(handshake.as_bytes()).await?;
        tls.flush().await?;

        let mut buf = Vec::with_capacity(64 * 1024);
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = tls.read(&mut tmp).await?;
            if n == 0 {
                bail!("EOF during WebSocket handshake");
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            if buf.len() > 32 * 1024 {
                bail!("WebSocket handshake headers too large");
            }
        };

        let hdr_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let status_line = hdr_str.lines().next().unwrap_or("");
        if !status_line.contains("101") {
            bail!("WebSocket upgrade rejected: {status_line}");
        }
        let no_context_takeover = hdr_str
            .to_ascii_lowercase()
            .contains("server_no_context_takeover");

        let leftover = buf.split_off(header_end + 4);
        Ok(Self {
            stream: tls,
            buf: leftover,
            no_context_takeover,
            decompressor: Decompress::new(false),
        })
    }

    /// Read the next complete text/binary WebSocket message, transparently handling
    /// fragmented frames, Ping/Pong control frames, and RFC 7692 permessage-deflate.
    pub async fn next_message(&mut self) -> anyhow::Result<Vec<u8>> {
        let mut assembled = Vec::new();
        let mut msg_compressed = false;
        let mut in_fragment = false;

        loop {
            let (fin, rsv1, opcode, payload) = self.read_frame().await?;
            match opcode {
                0x8 => bail!("WebSocket server sent Close frame"),
                0x9 => {
                    // Ping -> reply with masked Pong
                    self.send_pong(&payload).await?;
                    continue;
                }
                0xA => continue, // Pong
                0x1 | 0x2 => {
                    assembled.clear();
                    assembled.extend_from_slice(&payload);
                    msg_compressed = rsv1;
                    in_fragment = !fin;
                }
                0x0 => {
                    if !in_fragment {
                        bail!("unexpected continuation frame");
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        in_fragment = false;
                    }
                }
                other => bail!("unsupported WebSocket opcode: {other}"),
            }

            if !in_fragment {
                if msg_compressed {
                    return self.inflate_message(&assembled);
                }
                return Ok(assembled);
            }
        }
    }

    fn inflate_message(&mut self, compressed: &[u8]) -> anyhow::Result<Vec<u8>> {
        if self.no_context_takeover {
            self.decompressor.reset(false);
        }
        let mut input = Vec::with_capacity(compressed.len() + 4);
        input.extend_from_slice(compressed);
        input.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);

        let mut output = Vec::with_capacity(compressed.len() * 4 + 256);
        let mut out_chunk = [0u8; 32 * 1024];
        let mut consumed = 0usize;

        // Drain ALL decompressed output even after all compressed input bytes are consumed!
        loop {
            let before_in = self.decompressor.total_in();
            let before_out = self.decompressor.total_out();
            let in_slice = if consumed < input.len() {
                &input[consumed..]
            } else {
                &[]
            };
            let status = self.decompressor.decompress(
                in_slice,
                &mut out_chunk,
                FlushDecompress::Sync,
            )?;
            let delta_in = (self.decompressor.total_in() - before_in) as usize;
            let delta_out = (self.decompressor.total_out() - before_out) as usize;
            consumed += delta_in;
            if delta_out > 0 {
                output.extend_from_slice(&out_chunk[..delta_out]);
            }
            if matches!(status, flate2::Status::StreamEnd) {
                break;
            }
            if consumed >= input.len() && delta_out == 0 {
                break;
            }
            if delta_in == 0 && delta_out == 0 {
                break;
            }
        }
        Ok(output)
    }

    async fn read_exact_buffered(&mut self, n: usize) -> anyhow::Result<Vec<u8>> {
        while self.buf.len() < n {
            let mut tmp = [0u8; 16 * 1024];
            let got = self.stream.read(&mut tmp).await?;
            if got == 0 {
                bail!("WebSocket stream EOF");
            }
            self.buf.extend_from_slice(&tmp[..got]);
        }
        let rest = self.buf.split_off(n);
        let out = std::mem::replace(&mut self.buf, rest);
        Ok(out)
    }

    async fn read_frame(&mut self) -> anyhow::Result<(bool, bool, u8, Vec<u8>)> {
        let h2 = self.read_exact_buffered(2).await?;
        let fin = (h2[0] & 0x80) != 0;
        let rsv1 = (h2[0] & 0x40) != 0;
        let opcode = h2[0] & 0x0F;
        let masked = (h2[1] & 0x80) != 0;
        let len_code = h2[1] & 0x7F;

        let payload_len = match len_code {
            0..=125 => len_code as usize,
            126 => {
                let b = self.read_exact_buffered(2).await?;
                u16::from_be_bytes([b[0], b[1]]) as usize
            }
            127 => {
                let b = self.read_exact_buffered(8).await?;
                u64::from_be_bytes(b.try_into().unwrap()) as usize
            }
            _ => unreachable!(),
        };

        let mask = if masked {
            let b = self.read_exact_buffered(4).await?;
            Some([b[0], b[1], b[2], b[3]])
        } else {
            None
        };

        let mut payload = self.read_exact_buffered(payload_len).await?;
        if let Some(m) = mask {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= m[i & 3];
            }
        }
        Ok((fin, rsv1, opcode, payload))
    }

    async fn send_pong(&mut self, payload: &[u8]) -> anyhow::Result<()> {
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.push(0x8A); // FIN + Pong
        let len = payload.len().min(125);
        frame.push(0x80 | (len as u8)); // Masked
        let mut mask = [0u8; 4];
        rand::rng().fill_bytes(&mut mask);
        frame.extend_from_slice(&mask);
        for (i, &b) in payload[..len].iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream.write_all(&frame).await?;
        self.stream.flush().await?;
        Ok(())
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    #[test]
    fn test_permessage_deflate_large_payload_over_128kb() {
        // Regression test: payloads > 32KB / 128KB must inflate completely without truncation
        let original: Vec<u8> = (0..180_000).map(|i| b'a' + (i % 26) as u8).collect();
        let mut comp = Compress::new(Compression::default(), false);
        let mut compressed = vec![0u8; original.len() + 1024];
        comp.compress(&original, &mut compressed, FlushCompress::Sync)
            .unwrap();
        let n = comp.total_out() as usize;
        compressed.truncate(n);
        // Strip RFC 7692 trailing 0x00 0x00 0xff 0xff
        assert!(compressed.ends_with(&[0x00, 0x00, 0xff, 0xff]));
        compressed.truncate(compressed.len() - 4);

        let mut decomp = Decompress::new(false);
        let mut input = compressed.clone();
        input.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
        let mut output = Vec::new();
        let mut chunk = [0u8; 32 * 1024];
        let mut consumed = 0usize;
        loop {
            let bi = decomp.total_in();
            let bo = decomp.total_out();
            let slice = if consumed < input.len() { &input[consumed..] } else { &[] };
            let st = decomp.decompress(slice, &mut chunk, FlushDecompress::Sync).unwrap();
            let di = (decomp.total_in() - bi) as usize;
            let do_ = (decomp.total_out() - bo) as usize;
            consumed += di;
            if do_ > 0 {
                output.extend_from_slice(&chunk[..do_]);
            }
            if matches!(st, flate2::Status::StreamEnd) || (consumed >= input.len() && do_ == 0) || (di == 0 && do_ == 0) {
                break;
            }
        }
        assert_eq!(output.len(), original.len());
        assert_eq!(output, original);
    }
}
