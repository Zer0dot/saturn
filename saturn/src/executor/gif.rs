//! Bounded GIF container scan; no frame decoding or content transformation.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Frames {
    Static,
    Animated,
}

fn take<'a>(data: &'a [u8], cursor: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = cursor.checked_add(len)?;
    let part = data.get(*cursor..end)?;
    *cursor = end;
    Some(part)
}

fn subblocks(data: &[u8], cursor: &mut usize) -> Option<bool> {
    let mut nonempty = false;
    loop {
        let size = usize::from(*take(data, cursor, 1)?.first()?);
        if size == 0 {
            return Some(nonempty);
        }
        take(data, cursor, size)?;
        nonempty = true;
    }
}

fn palette(data: &[u8], cursor: &mut usize, packed: u8) -> Option<()> {
    if packed & 0x80 != 0 {
        let entries = 1usize << (usize::from(packed & 0x07) + 1);
        take(data, cursor, entries * 3)?;
    }
    Some(())
}

/// Only structurally complete, exactly terminated containers are classifiable.
/// Unknown extensions or extra graphic blocks cannot be called a static image.
pub(super) fn classify(data: &[u8]) -> Option<Frames> {
    if !matches!(data.get(..6)?, b"GIF87a" | b"GIF89a") {
        return None;
    }
    let mut cursor = 6;
    let screen = take(data, &mut cursor, 7)?;
    if screen[..2] == [0, 0] || screen[2..4] == [0, 0] {
        return None;
    }
    palette(data, &mut cursor, screen[4])?;
    let mut frames = 0usize;
    let mut loops = false;
    loop {
        match *take(data, &mut cursor, 1)?.first()? {
            0x2c => {
                let image = take(data, &mut cursor, 9)?;
                if image[4..6] == [0, 0] || image[6..8] == [0, 0] {
                    return None;
                }
                palette(data, &mut cursor, image[8])?;
                if !matches!(*take(data, &mut cursor, 1)?.first()?, 2..=8) {
                    return None;
                }
                if !subblocks(data, &mut cursor)? {
                    return None;
                }
                frames += 1;
            }
            0x21 => match *take(data, &mut cursor, 1)?.first()? {
                0xf9 => {
                    if take(data, &mut cursor, 1)? != [4] {
                        return None;
                    }
                    take(data, &mut cursor, 4)?;
                    if take(data, &mut cursor, 1)? != [0] {
                        return None;
                    }
                }
                0xfe => {
                    subblocks(data, &mut cursor)?;
                }
                0xff => {
                    if take(data, &mut cursor, 1)? != [11] {
                        return None;
                    }
                    let name = take(data, &mut cursor, 11)?;
                    if !matches!(name, b"NETSCAPE2.0" | b"ANIMEXTS1.0") {
                        return None;
                    }
                    if !subblocks(data, &mut cursor)? {
                        return None;
                    }
                    loops = true;
                }
                _ => return None,
            },
            0x3b if cursor == data.len() && frames > 0 => {
                return Some(if loops || frames > 1 {
                    Frames::Animated
                } else {
                    Frames::Static
                });
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIC: &[u8] = include_bytes!("../../tests/fixtures/media/static.gif");
    const ANIMATED: &[u8] = include_bytes!("../../tests/fixtures/media/animated.gif");

    #[test]
    fn classifies_complete_static_and_animated_containers() {
        assert_eq!(classify(STATIC), Some(Frames::Static));
        assert_eq!(classify(ANIMATED), Some(Frames::Animated));
        let mut two_frames = STATIC.to_vec();
        let image = &STATIC[25..STATIC.len() - 1];
        two_frames.splice(
            two_frames.len() - 1..two_frames.len() - 1,
            image.iter().copied(),
        );
        assert_eq!(classify(&two_frames), Some(Frames::Animated));
    }

    #[test]
    fn malformed_or_ambiguous_containers_cannot_claim_static() {
        for data in [
            &STATIC[..5],
            &STATIC[..STATIC.len() - 1],
            &ANIMATED[..ANIMATED.len() - 1],
            &STATIC[..STATIC.len() - 3],
        ] {
            assert_eq!(classify(data), None);
        }
        let mut trailing = STATIC.to_vec();
        trailing.extend_from_slice(b"extra");
        assert_eq!(classify(&trailing), None);
        let mut comment = STATIC.to_vec();
        comment.splice(25..25, [0x21, 0xfe, 1, 0x2c, 0]);
        assert_eq!(classify(&comment), Some(Frames::Static));
        let mut plain_text = STATIC.to_vec();
        plain_text.splice(25..25, [0x21, 0x01]);
        assert_eq!(classify(&plain_text), None);
        let mut unknown = STATIC.to_vec();
        unknown.splice(25..25, [0x21, 0xf0]);
        assert_eq!(classify(&unknown), None);
        let mut fake_second_frame = STATIC.to_vec();
        fake_second_frame.splice(
            fake_second_frame.len() - 1..fake_second_frame.len() - 1,
            [0x2c],
        );
        assert_eq!(classify(&fake_second_frame), None);
        let mut malformed_palette = STATIC.to_vec();
        malformed_palette[10] = 0x87;
        assert_eq!(classify(&malformed_palette), None);
    }
}
