//! Bounded PNG/APNG chunk scan; no pixel decoding or frame extraction.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Frames {
    Static,
    Animated,
}

/// A structurally complete PNG with no APNG control is a still image.
pub(super) fn classify(data: &[u8]) -> Option<Frames> {
    if data.get(..8)? != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut cursor = 8usize;
    let mut chunks = 0;
    let mut images = 0;
    let mut animation_frames = 0u32;
    let mut expected_frames = None;
    while cursor < data.len() {
        let header = data.get(cursor..cursor.checked_add(8)?)?;
        let len = usize::try_from(u32::from_be_bytes(header[..4].try_into().ok()?)).ok()?;
        cursor += 8;
        let end = cursor.checked_add(len)?;
        let payload = data.get(cursor..end)?;
        cursor = end;
        data.get(cursor..cursor.checked_add(4)?)?;
        cursor += 4;
        match &header[4..8] {
            b"IHDR" if chunks == 0 && len == 13 => {
                if payload[..4] == [0; 4] || payload[4..8] == [0; 4] {
                    return None;
                }
            }
            b"IDAT" if chunks > 0 && !payload.is_empty() => images += 1,
            b"IEND" if chunks > 0 && len == 0 && cursor == data.len() && images > 0 => {
                return match expected_frames {
                    None if animation_frames == 0 => Some(Frames::Static),
                    Some(n) if animation_frames == n => Some(Frames::Animated),
                    _ => None,
                };
            }
            b"acTL" if chunks > 0 && expected_frames.is_none() && len == 8 => {
                let n = u32::from_be_bytes(payload[..4].try_into().ok()?);
                if n == 0 {
                    return None;
                }
                expected_frames = Some(n);
            }
            b"fcTL" if expected_frames.is_some() && len == 26 => {
                animation_frames = animation_frames.checked_add(1)?;
            }
            b"fdAT" if expected_frames.is_some() && len > 4 => {}
            b"PLTE" | b"tRNS" | b"gAMA" | b"sRGB" | b"iCCP" | b"pHYs" | b"tEXt" | b"zTXt"
            | b"iTXt" | b"bKGD" | b"sBIT" | b"cHRM" | b"eXIf" | b"tIME"
                if chunks > 0 => {}
            _ => return None,
        }
        chunks += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIC: &[u8] = include_bytes!("../../tests/fixtures/media/static.png");
    const ANIMATED: &[u8] = include_bytes!("../../tests/fixtures/media/animated.png");

    #[test]
    fn static_and_apng_fixtures_classify_without_decoding() {
        assert_eq!(classify(STATIC), Some(Frames::Static));
        assert_eq!(classify(ANIMATED), Some(Frames::Animated));
        let existing = include_bytes!("../../tests/fixtures/deepseek_image/one_pixel.png");
        assert_eq!(classify(existing), Some(Frames::Static));
        let marker = include_bytes!("../../tests/fixtures/media/static-marker.png");
        assert!(marker.windows(4).any(|part| part == b"acTL"));
        assert_eq!(classify(marker), Some(Frames::Static));
    }

    #[test]
    fn malformed_or_ambiguous_png_fails_closed() {
        for data in [
            &STATIC[..7],
            &STATIC[..STATIC.len() - 1],
            &ANIMATED[..ANIMATED.len() - 1],
        ] {
            assert_eq!(classify(data), None);
        }
        let mut trailing = STATIC.to_vec();
        trailing.push(0);
        assert_eq!(classify(&trailing), None);
        let mut missing_animation_control = ANIMATED.to_vec();
        missing_animation_control[37..41].copy_from_slice(b"JUNK");
        assert_eq!(classify(&missing_animation_control), None);
        let mut declared_frames = ANIMATED.to_vec();
        declared_frames[41..45].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(classify(&declared_frames), None);
        let mut unknown = STATIC.to_vec();
        unknown[37..41].copy_from_slice(b"JUNK");
        assert_eq!(classify(&unknown), None);
    }
}
