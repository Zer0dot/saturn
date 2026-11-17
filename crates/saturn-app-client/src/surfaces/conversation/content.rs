use super::{AttachmentDisplay, AttachmentState};
use crate::ui::file_markers::{parse_file_markers, FileMarkerToken};

#[derive(PartialEq)]
pub(super) enum Part {
    Text(String),
    File(AttachmentDisplay),
}

pub(super) fn parts(
    text: &str,
    attachments: &[AttachmentDisplay],
    used: &mut std::collections::HashSet<String>,
) -> Vec<Part> {
    let mut output = Vec::new();
    for token in parse_file_markers(text) {
        match token {
            FileMarkerToken::File { filename, mime } => {
                let name = filename.rsplit('/').next().unwrap_or(&filename);
                let known = attachments
                    .iter()
                    .find(|file| file.id == format!("file:{filename}") || file.name == name);
                let attachment = known.cloned().unwrap_or_else(|| AttachmentDisplay {
                    id: format!("file:{filename}"),
                    name: name.to_owned(),
                    detail: mime.clone(),
                    state: AttachmentState::Ready,
                    image_src: (mime.starts_with("image/") && !mime.starts_with("image/svg+xml"))
                        .then(|| format!("{}/files/{name}", crate::canvas::ApiBase)),
                });
                used.insert(attachment.id.clone());
                output.push(Part::File(attachment));
            }
            FileMarkerToken::Text(mut text) => {
                while let Some(start) = text.find("[attachment:") {
                    let Some(end) = text[start..].find(']').map(|end| start + end + 1) else {
                        break;
                    };
                    if start > 0 {
                        output.push(Part::Text(text[..start].to_owned()));
                    }
                    let marker = &text[start..end];
                    let file = marker[12..marker.len() - 1]
                        .parse::<usize>()
                        .ok()
                        .and_then(|index| index.checked_sub(1))
                        .and_then(|index| attachments.get(index));
                    if let Some(file) = file {
                        used.insert(file.id.clone());
                        output.push(Part::File(file.clone()));
                    } else {
                        output.push(Part::Text(marker.to_owned()));
                    }
                    text = &text[end..];
                }
                if !text.is_empty() {
                    output.push(Part::Text(text.to_owned()));
                }
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts(text: &str, attachments: &[AttachmentDisplay]) -> Vec<Part> {
        super::parts(text, attachments, &mut std::collections::HashSet::new())
    }
    fn file() -> AttachmentDisplay {
        AttachmentDisplay {
            id: "file:photo.png".into(),
            name: "photo.png".into(),
            detail: "image/png".into(),
            state: AttachmentState::Ready,
            image_src: Some("/api/v1/files/photo.png".into()),
        }
    }
    #[test]
    fn final_and_pending_markers_keep_position_without_a_trailing_duplicate() {
        for marker in ["[attachment:1]", "[File: photo.png (image/png)]"] {
            let parts = parts(&format!("Before {marker} after"), &[file()]);
            assert!(
                matches!(&parts[..], [Part::Text(before),Part::File(image),Part::Text(after)]
                if before=="Before " && after==" after" && image.name=="photo.png" && image.image_src.is_some())
            );
        }
    }
    #[test]
    fn unknown_and_invalid_indices_are_literal_and_do_not_consume_other_files() {
        let result = parts("[attachment:0] [attachment:9] [attachment:x]", &[file()]);
        assert!(result.iter().all(|part| matches!(part, Part::Text(_))));
        assert_eq!(
            result
                .into_iter()
                .map(|part| match part {
                    Part::Text(value) => value,
                    _ => unreachable!(),
                })
                .collect::<String>(),
            "[attachment:0] [attachment:9] [attachment:x]"
        );
        assert!(
            matches!(&parts("[attachment#1]",&[])[..],[Part::Text(text)]if text=="[attachment#1]")
        );
    }
    #[test]
    fn streaming_file_markers_use_same_safe_file_identity_and_svg_is_not_embedded() {
        assert!(
            matches!(&parts("[File: plot.png (image/png)]",&[])[..],[Part::File(file)]
            if file.id=="file:plot.png" && file.image_src.as_deref()==Some("/api/v1/files/plot.png"))
        );
        assert!(
            matches!(&parts("[File: plot.svg (image/svg+xml)]",&[])[..],[Part::File(file)]if file.image_src.is_none())
        );
    }
}
