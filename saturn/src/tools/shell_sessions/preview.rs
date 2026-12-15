use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

pub(super) fn set_page(page: &mut Value, bytes: &[u8]) {
    let (output, encoding, used) = match std::str::from_utf8(bytes) {
        Ok(text) => (text.to_owned(), "utf8", bytes.len()),
        Err(e) if e.error_len().is_none() && e.valid_up_to() > 0 => {
            let n = e.valid_up_to();
            (
                std::str::from_utf8(&bytes[..n]).unwrap().to_owned(),
                "utf8",
                n,
            )
        }
        Err(_) => (STANDARD.encode(bytes), "base64", bytes.len()),
    };
    page["output"] = json!(output);
    page["encoding"] = json!(encoding);
    page["next_offset"] = json!(page["offset"].as_u64().unwrap() + used as u64);
}

// Ingress measures the JSON string containing the serialized tool response.
pub(crate) fn bound_preview(value: &mut Value, limit: usize) {
    while serde_json::to_string(&value.to_string()).unwrap().len() > limit {
        let Some((key, text)) = ["stdout", "stderr", "output"]
            .into_iter()
            .filter_map(|key| Some((key, value[key].as_str()?)))
            .max_by_key(|(_, text)| text.len())
        else {
            break;
        };
        let mut end = text.floor_char_boundary(text.len() / 2);
        if key == "output" {
            let binary = value["encoding"] == "base64";
            if binary {
                end -= end % 4;
            }
            if end == 0 {
                break;
            }
            let used = if binary { end / 4 * 3 } else { end };
            value[key] = json!(&text[..end]);
            value["next_offset"] = json!(value["offset"].as_u64().unwrap() + used as u64);
        } else {
            if text.is_empty() {
                break;
            }
            value[key] = json!(&text[..end]);
            value[format!("{key}_truncated")] = json!(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn clipped_pages_round_trip_retained_bytes(
            bytes in prop_oneof![prop::collection::vec(any::<u8>(),1..3000),".{1,1000}".prop_map(String::into_bytes)],
            limit in 256usize..1024,
        ) {
            let mut offset = 0;
            while offset < bytes.len() {
                let mut page = json!({"handle":"h", "state":{"exit_code":7},"offset":offset});
                set_page(&mut page,&bytes[offset..]);
                bound_preview(&mut page,limit);
                prop_assert!(serde_json::to_string(&page.to_string()).unwrap().len() <= limit);
                let next = page["next_offset"].as_u64().unwrap() as usize;
                prop_assert!(next > offset);
                let text = page["output"].as_str().unwrap();
                let decoded = if page["encoding"] == "base64" {STANDARD.decode(text).unwrap()} else {text.as_bytes().to_vec()};
                prop_assert_eq!(decoded,&bytes[offset..next]);
                prop_assert_eq!(page["state"]["exit_code"].as_i64(),Some(7));
                offset = next;
            }
        }
    }
}
