//! Bounded WebP RIFF scan; no image decoding or frame extraction.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Frames {
    Static,
    Animated,
}

fn next_chunk<'a>(data: &'a [u8], cursor: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let header = data.get(*cursor..cursor.checked_add(8)?)?;
    let len = usize::try_from(u32::from_le_bytes(header[4..8].try_into().ok()?)).ok()?;
    *cursor += 8;
    let end = cursor.checked_add(len)?;
    let payload = data.get(*cursor..end)?;
    *cursor = end;
    if len % 2 != 0 {
        if *data.get(*cursor)? != 0 {
            return None;
        }
        *cursor += 1;
    }
    Some((&header[..4], payload))
}

fn frame_data(data: &[u8]) -> Option<()> {
    let mut images = 0;
    let mut cursor = 0;
    while cursor < data.len() {
        let (kind, body) = next_chunk(data, &mut cursor)?;
        match kind {
            b"ALPH" if !body.is_empty() => {}
            b"VP8 " | b"VP8L" if !body.is_empty() => images += 1,
            _ => return None,
        }
    }
    (images == 1).then_some(())
}

/// Only complete RIFF containers with an unambiguous static/animated layout.
pub(super) fn classify(data: &[u8]) -> Option<Frames> {
    if data.get(..4)? != b"RIFF" || data.get(8..12)? != b"WEBP" {
        return None;
    }
    let size = usize::try_from(u32::from_le_bytes(data.get(4..8)?.try_into().ok()?)).ok()?;
    if size.checked_add(8)? != data.len() {
        return None;
    }
    let body = data.get(12..)?;
    let mut cursor = 0;
    let (first, first_body) = next_chunk(body, &mut cursor)?;
    if matches!(first, b"VP8 " | b"VP8L") {
        return (cursor == body.len() && !first_body.is_empty()).then_some(Frames::Static);
    }
    if first != b"VP8X"
        || first_body.len() != 10
        || first_body[0] & 0xc1 != 0
        || first_body[1..4] != [0, 0, 0]
    {
        return None;
    }
    let animated = first_body[0] & 0x02 != 0;
    let mut images = 0;
    let mut anim = 0;
    let mut frames = 0;
    while cursor < body.len() {
        let (kind, payload) = next_chunk(body, &mut cursor)?;
        match kind {
            b"ICCP" | b"EXIF" | b"XMP " | b"ALPH" if !payload.is_empty() => {}
            b"VP8 " | b"VP8L" if !payload.is_empty() => images += 1,
            b"ANIM" if payload.len() == 6 => anim += 1,
            b"ANMF" if payload.len() >= 16 => {
                frame_data(&payload[16..])?;
                frames += 1;
            }
            _ => return None,
        }
    }
    match (animated, images, anim, frames) {
        (false, 1, 0, 0) => Some(Frames::Static),
        (true, 0, 1, 1..) => Some(Frames::Animated),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIC: &[u8] = include_bytes!("../../tests/fixtures/media/static.webp");
    const ANIMATED: &[u8] = include_bytes!("../../tests/fixtures/media/animated.webp");

    #[test]
    fn static_and_animated_fixtures_classify_without_decoding() {
        assert_eq!(classify(STATIC), Some(Frames::Static));
        assert_eq!(classify(ANIMATED), Some(Frames::Animated));
        let extended = include_bytes!("../../tests/fixtures/media/static-extended.webp");
        assert_eq!(classify(extended), Some(Frames::Static));
        let marker = include_bytes!("../../tests/fixtures/media/static-marker.webp");
        assert!(marker.windows(4).any(|part| part == b"ANIM"));
        assert_eq!(classify(marker), Some(Frames::Static));
    }

    #[test]
    fn truncated_mismatched_and_ambiguous_riff_fails_closed() {
        for data in [
            &STATIC[..11],
            &STATIC[..STATIC.len() - 1],
            &ANIMATED[..ANIMATED.len() - 1],
        ] {
            assert_eq!(classify(data), None);
        }
        let mut extra = STATIC.to_vec();
        extra.extend_from_slice(b"extra");
        assert_eq!(classify(&extra), None);
        let mut wrong_size = STATIC.to_vec();
        wrong_size[4] = wrong_size[4].wrapping_add(2);
        assert_eq!(classify(&wrong_size), None);
        let mut missing_flag = ANIMATED.to_vec();
        missing_flag[20] &= !0x02;
        assert_eq!(classify(&missing_flag), None);
        let mut missing_frame = ANIMATED.to_vec();
        missing_frame[44..48].copy_from_slice(b"JUNK");
        assert_eq!(classify(&missing_frame), None);
        let mut bad_pad = STATIC.to_vec();
        *bad_pad.last_mut().unwrap() = 1;
        assert_eq!(classify(&bad_pad), None);
        let mut bad_frame_chunk = ANIMATED.to_vec();
        bad_frame_chunk[72..76].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(classify(&bad_frame_chunk), None);
        let mut fake_anim_data = STATIC.to_vec();
        fake_anim_data[12..16].copy_from_slice(b"ANIM");
        assert_eq!(classify(&fake_anim_data), None);
    }
}
