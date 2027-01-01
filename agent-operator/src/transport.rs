//! GROVE/1 framing. Never consume application bytes during admission.
use anyhow::{Result, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub async fn open<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    token: &str,
    observe: bool,
) -> Result<()> {
    ensure!(
        (32..=8192).contains(&token.len()) && token.bytes().all(|c| c.is_ascii_graphic()),
        "invalid grant"
    );
    let mut frame = b"GRV1".to_vec();
    frame.push(u8::from(observe));
    frame.extend_from_slice(&(token.len() as u16).to_be_bytes());
    frame.extend_from_slice(token.as_bytes());
    io.write_all(&frame).await?;
    io.flush().await?;
    ensure!(io.read_u8().await? == 1, "stream admission denied");
    Ok(())
}

#[allow(dead_code)]
pub async fn read<S: AsyncRead + Unpin>(io: &mut S) -> Result<(String, bool)> {
    let mut head = [0; 7];
    io.read_exact(&mut head).await?;
    let n = u16::from_be_bytes([head[5], head[6]]) as usize;
    ensure!(
        &head[..4] == b"GRV1" && head[4] <= 1 && (32..=8192).contains(&n),
        "invalid header"
    );
    let mut token = vec![0; n];
    io.read_exact(&mut token).await?;
    ensure!(token.iter().all(u8::is_ascii_graphic), "invalid token");
    Ok((String::from_utf8(token)?, head[4] == 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn splits_at_exact_boundary() -> Result<()> {
        let (mut a, mut b) = tokio::io::duplex(8);
        let token = "t".repeat(8192);
        let send = async {
            open(&mut a, &token, true).await?;
            a.write_all(b"\0SSH").await?;
            Ok::<_, anyhow::Error>(())
        };
        let receive = async {
            assert_eq!(read(&mut b).await?, (token.clone(), true));
            b.write_u8(1).await?;
            let mut payload = [0; 4];
            b.read_exact(&mut payload).await?;
            assert_eq!(&payload, b"\0SSH");
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(send, receive)?;
        for h in [
            b"GRV1\x02\x00\x20",
            b"GRV1\x00\x20\x01",
            b"GET / H",
            b"GRV1\x00\x00\x00",
        ] {
            assert!(read(&mut &h[..]).await.is_err());
        }
        Ok(())
    }
}

/// The optional network listener accepts fixed protocols, never a host or port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Device,
    Enrollment,
    Fleet,
    SessionFleet,
    Service,
}

impl Channel {
    pub async fn write(self, io: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        io.write_all(match self {
            Self::Device => b"GRD1",
            Self::Enrollment => b"GRE1",
            Self::SessionFleet => b"GRH1",
            Self::Fleet => b"GRF1",
            Self::Service => b"GRS1",
        })
        .await?;
        io.flush().await?;
        Ok(())
    }

    pub async fn read(io: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let mut tag = [0; 4];
        io.read_exact(&mut tag).await?;
        match &tag {
            b"GRD1" => Ok(Self::Device),
            b"GRE1" => Ok(Self::Enrollment),
            b"GRH1" => Ok(Self::SessionFleet),
            b"GRF1" => Ok(Self::Fleet),
            b"GRS1" => Ok(Self::Service),
            _ => anyhow::bail!("unknown Grove protocol"),
        }
    }
}
