//! Client-side PNG preparation before Blossom hashes and signs the payload.
use crate::error::CliError;

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const MAX_PIXELS: u64 = 25_000_000; // Match the relay's image dimension limit.
const MAX_ANIMATION_PIXELS: u64 = 2 * MAX_PIXELS;
static PNG_WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn malformed() -> CliError {
    CliError::Usage("invalid PNG attachment".into())
}

pub(crate) fn is_png(bytes: &[u8]) -> bool {
    bytes.starts_with(SIGNATURE)
}

/// Yield to ACP cancellation before any uploads. The worker holds its slot
/// until it exits, including when the awaiting prompt has been aborted.
pub(crate) async fn prepare_async(bytes: Vec<u8>) -> Result<Vec<u8>, CliError> {
    run_worker(|| prepare(bytes)).await
}

async fn run_worker(
    prepare: impl FnOnce() -> Result<Vec<u8>, CliError> + Send + 'static,
) -> Result<Vec<u8>, CliError> {
    let permit = PNG_WORKERS
        .acquire()
        .await
        .map_err(|error| CliError::Other(format!("PNG worker unavailable: {error}")))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        prepare()
    })
    .await
    .map_err(|error| CliError::Other(format!("PNG worker failed: {error}")))?
}

/// Remove chunks the relay forbids, in place, after the caller bounds the
/// encoded size. Keep the encoded samples and supported rendering chunks.
/// ICC-only color profiles (including Display P3) cannot travel through the
/// relay. Removing them preserves samples but can change displayed colors.
pub(crate) fn prepare(mut bytes: Vec<u8>) -> Result<Vec<u8>, CliError> {
    if !is_png(&bytes) {
        return Err(malformed());
    }
    let mut read = SIGNATURE.len();
    let mut write = read;
    let mut snapshot = false;
    let mut animation_frames = 0;
    let mut last_was_idat = false;
    let mut saw_idat = false;
    loop {
        let header = bytes.get(read..read + 8).ok_or_else(malformed)?;
        let len = u32::from_be_bytes(header[..4].try_into().map_err(|_| malformed())?) as usize;
        let kind = &header[4..];
        let end = read
            .checked_add(12)
            .and_then(|start| start.checked_add(len))
            .filter(|&end| end <= bytes.len())
            .ok_or_else(malformed)?;
        let crc = u32::from_be_bytes(bytes[end - 4..end].try_into().map_err(|_| malformed())?);
        if !kind.iter().all(u8::is_ascii_alphabetic)
            || kind[2].is_ascii_lowercase()
            || crc != crc32fast::hash(&bytes[read + 4..end - 4])
            || ((read == SIGNATURE.len()) != (kind == b"IHDR"))
        {
            return Err(malformed());
        }
        let is_idat = kind == b"IDAT";
        if is_idat && saw_idat && !last_was_idat {
            return Err(malformed());
        }
        saw_idat |= is_idat;
        last_was_idat = is_idat;
        if kind == b"fcTL" {
            animation_frames += 1;
        }
        let done = kind == b"IEND";
        if done && (len != 0 || end != bytes.len()) {
            return Err(malformed());
        }
        let keep = match kind {
            b"tEXt" => {
                let payload = &bytes[read + 8..end - 4];
                let is_snapshot = payload.starts_with(b"buzz_agent_snapshot\0")
                    || payload.starts_with(b"buzz_team_snapshot\0");
                if is_snapshot && snapshot {
                    return Err(CliError::Usage(
                        "PNG contains multiple Buzz snapshots".into(),
                    ));
                }
                snapshot |= is_snapshot;
                is_snapshot
            }
            // Match the rendering chunks accepted by buzz-media. Keep image
            // data, palette, transparency and animation chunks verbatim.
            b"IHDR" | b"PLTE" | b"IDAT" | b"IEND" | b"cHRM" | b"gAMA" | b"sBIT" | b"sRGB"
            | b"bKGD" | b"hIST" | b"tRNS" | b"sPLT" | b"acTL" | b"fcTL" | b"fdAT" => true,
            _ if kind[0].is_ascii_lowercase() => false,
            _ => return Err(malformed()),
        };
        if keep {
            if write != read {
                bytes.copy_within(read..end, write);
            }
            write += end - read;
        }
        if done {
            break;
        }
        read = end;
    }

    bytes.truncate(write);
    validate_pixels(&bytes, animation_frames)?;
    Ok(bytes)
}

fn validate_pixels(bytes: &[u8], animation_frames: u32) -> Result<(), CliError> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    // Check geometry as soon as IHDR is read. Decode rows so a large canvas
    // never forces allocation of an entire frame.
    let info = decoder.read_header_info().map_err(|_| malformed())?;
    let pixels = u64::from(info.width) * u64::from(info.height);
    if pixels > MAX_PIXELS {
        return Err(CliError::Usage(
            "PNG attachment exceeds 25 megapixels".into(),
        ));
    }
    let mut reader = decoder.read_info().map_err(|_| malformed())?;
    if reader
        .info()
        .animation_control
        .map_or(0, |control| control.num_frames)
        != animation_frames
    {
        return Err(malformed());
    }
    // APNG may contain a separate default image before the animation frames.
    let later_frames =
        animation_frames.saturating_sub(u32::from(reader.info().frame_control.is_some()));
    while reader.next_row().map_err(|_| malformed())?.is_some() {}

    let mut decoded_pixels = pixels;
    for _ in 0..later_frames {
        let frame = reader.next_frame_info().map_err(|_| malformed())?;
        decoded_pixels += u64::from(frame.width) * u64::from(frame.height);
        if decoded_pixels > MAX_ANIMATION_PIXELS {
            return Err(CliError::Usage(
                "animated PNG attachment exceeds 50 million decoded pixels".into(),
            ));
        }
        while reader.next_row().map_err(|_| malformed())?.is_some() {}
    }
    reader.finish().map_err(|_| malformed())?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn rgba_png(pixel: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[pixel, [42, 210, 91, 64]].concat())
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    pub(crate) fn with_chunks(clean: &[u8], chunks: &[([u8; 4], &[u8])]) -> Vec<u8> {
        let mut out = clean[..33].to_vec(); // Signature and IHDR.
        for (kind, payload) in chunks {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            let crc_start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out.extend_from_slice(&crc32fast::hash(&out[crc_start..]).to_be_bytes());
        }
        out.extend_from_slice(&clean[33..]);
        out
    }

    // RFC 1950 zlib stream for an empty synthetic ICC payload. Preparation
    // treats the profile as opaque, including the profile name.
    pub(crate) const ICC_CHUNK: &[u8] = b"Display P3\0\0\x78\x9c\x03\x00\x00\x00\x00\x01";
    pub(crate) const PHYS_CHUNK: &[u8] = b"\0\0\x16\x25\0\0\x16\x25\x01";

    #[test]
    fn preserves_encoded_pixels_appearance_chunks_and_snapshot_bytes() {
        let clean = rgba_png([80, 119, 210, 180]);
        assert_eq!(prepare(clean.clone()).unwrap(), clean);
        let dirty = with_chunks(
            &clean,
            &[
                (*b"iCCP", ICC_CHUNK),
                (*b"pHYs", PHYS_CHUNK),
                (*b"tEXt", b"Comment\0synthetic"),
            ],
        );
        let prepared = prepare(dirty).unwrap();
        assert_eq!(prepared, clean); // Keeps every IDAT byte.

        let srgb = with_chunks(&clean, &[(*b"sRGB", &[0])]);
        let dirty = with_chunks(&srgb, &[(*b"pHYs", PHYS_CHUNK)]);
        assert_eq!(prepare(dirty).unwrap(), srgb);

        for keyword in [
            b"buzz_agent_snapshot\0{}".as_slice(),
            b"buzz_team_snapshot\0{}",
        ] {
            let snapshot = with_chunks(&clean, &[(*b"tEXt", keyword)]);
            assert_eq!(prepare(snapshot.clone()).unwrap(), snapshot);
            let dirty_snapshot = with_chunks(&snapshot, &[(*b"tEXt", b"Comment\0synthetic")]);
            assert_eq!(prepare(dirty_snapshot).unwrap(), snapshot);
            let duplicate = with_chunks(&snapshot, &[(*b"tEXt", keyword)]);
            assert!(prepare(duplicate).is_err());
        }
    }

    #[test]
    fn validates_later_animation_frames() {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_animated(2, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[200, 30, 90, 128]).unwrap();
        writer.write_image_data(&[21, 40, 180, 64]).unwrap();
        writer.finish().unwrap();
        assert_eq!(prepare(bytes.clone()).unwrap(), bytes);
        let metadata = with_chunks(&bytes, &[(*b"pHYs", PHYS_CHUNK)]);
        assert_eq!(prepare(metadata).unwrap(), bytes);

        let fd_at = bytes.windows(4).position(|kind| kind == b"fdAT").unwrap();
        let length = u32::from_be_bytes(bytes[fd_at - 4..fd_at].try_into().unwrap()) as usize;
        let end = fd_at + 4 + length;
        bytes[fd_at + 8..end].fill(0); // Preserve the APNG sequence number.
        let crc = crc32fast::hash(&bytes[fd_at..end]).to_be_bytes();
        bytes[end..end + 4].copy_from_slice(&crc);
        assert!(prepare(bytes).is_err());
    }

    #[tokio::test]
    async fn cancelling_wait_for_preparation_prevents_upload_continuation() {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let (upload, uploaded) = tokio::sync::oneshot::channel();
        let preparation = tokio::spawn(async move {
            run_worker(move || {
                started.send(()).unwrap();
                resume.blocking_recv().unwrap();
                Ok(Vec::new())
            })
            .await
            .unwrap();
            upload.send(()).unwrap();
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        preparation.abort();
        assert!(preparation.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        assert!(uploaded.await.is_err());
    }

    #[test]
    fn rejects_bad_framing_crc_and_pixel_data() {
        let clean = rgba_png([80, 119, 210, 180]);
        for length in 0..clean.len() {
            assert!(prepare(clean[..length].to_vec()).is_err());
        }
        let mut corrupt = with_chunks(&clean, &[(*b"pHYs", PHYS_CHUNK)]);
        corrupt[41] ^= 1;
        assert!(prepare(corrupt).is_err());
        let mut trailing = clean.clone();
        trailing.push(0);
        assert!(prepare(trailing).is_err());
        let mut broken_data = with_chunks(&clean, &[(*b"IDAT", b"invalid deflate")]);
        // Remove the original IDAT so the invalid stream is the only one.
        let original_idat = broken_data
            .windows(4)
            .rposition(|chunk| chunk == b"IDAT")
            .unwrap()
            - 4;
        let iend = broken_data.len() - 12;
        broken_data.drain(original_idat..iend);
        assert!(prepare(broken_data).is_err());
    }
}
