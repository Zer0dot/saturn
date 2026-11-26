use super::*;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

struct Registry {
    address: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    manifest_digest: String,
    layer_paths: Vec<String>,
}

impl Registry {
    fn new(failure: Option<&str>) -> Self {
        let config =
            br#"{"config":{"Labels":{"org.opencontainers.image.version":"fixture"}}}"#.to_vec();
        let layers = [
            tar_with(&[("etc/hello", b"lower"), ("obsolete", b"remove")]),
            tar_with(&[("etc/hello", b"verified"), (".wh.obsolete", b"")]),
        ];
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": manifest::IMAGE_MANIFEST_MEDIA_TYPE,
            "config": descriptor(&config, manifest::IMAGE_CONFIG_MEDIA_TYPE),
            "layers": layers.iter().map(|b| descriptor(b, manifest::IMAGE_LAYER_MEDIA_TYPE)).collect::<Vec<_>>()
        })).unwrap();
        let manifest_digest = digest(&manifest);
        let mut routes = BTreeMap::new();
        routes.insert("/v2/".into(), (200, b"{}".to_vec(), "application/json"));
        for reference in ["pinned", manifest_digest.as_str()] {
            routes.insert(
                format!("/v2/fixture/tenant/manifests/{reference}"),
                (
                    if failure == Some("manifest") {
                        503
                    } else {
                        200
                    },
                    if failure == Some("manifest-digest") {
                        [manifest.as_slice(), b" "].concat()
                    } else {
                        manifest.clone()
                    },
                    manifest::IMAGE_MANIFEST_MEDIA_TYPE,
                ),
            );
        }
        routes.insert(
            blob_path(&config),
            (200, config, "application/octet-stream"),
        );
        let layer_paths: Vec<_> = layers.iter().map(|b| blob_path(b)).collect();
        for (index, layer) in layers.into_iter().enumerate() {
            let body = match (failure, index) {
                (Some("digest"), 1) => tar_with(&[("etc/hello", b"forged")]),
                (Some("truncated"), 1) => layer[..layer.len() / 2].to_vec(),
                _ => layer,
            };
            routes.insert(
                layer_paths[index].clone(),
                (200, body, "application/octet-stream"),
            );
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line.is_empty() {
                    break;
                }
                let path = line.split_whitespace().nth(1).unwrap().to_string();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                seen.lock().unwrap().push(path.clone());
                let missing = (404, Vec::new(), "application/json");
                let (status, body, media) = routes.get(&path).unwrap_or(&missing);
                let response = format!(
                    "HTTP/1.1 {status} fixture\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        Self {
            address,
            requests,
            thread: Some(thread),
            manifest_digest,
            layer_paths,
        }
    }

    fn image(&self, pinned_digest: bool) -> String {
        if pinned_digest {
            format!("{}/fixture/tenant@{}", self.address, self.manifest_digest)
        } else {
            format!("{}/fixture/tenant:pinned", self.address)
        }
    }

    fn client(&self) -> Client {
        Client::new(ClientConfig {
            protocol: oci_client::client::ClientProtocol::Http,
            ..Default::default()
        })
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.address).unwrap());
        self.thread.take().unwrap().join().unwrap();
    }
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn descriptor(bytes: &[u8], media: &str) -> serde_json::Value {
    serde_json::json!({"digest": digest(bytes), "size": bytes.len(), "mediaType": media})
}

fn blob_path(bytes: &[u8]) -> String {
    format!("/v2/fixture/tenant/blobs/{}", digest(bytes))
}

fn tar_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        builder.append_data(&mut header, name, *bytes).unwrap();
    }
    builder.into_inner().unwrap()
}

fn legacy_cache(parent: &Path) -> PathBuf {
    let root = parent.join("rootfs");
    fs::create_dir_all(root.join("etc")).unwrap();
    fs::write(root.join("etc/hello"), b"legacy bytes").unwrap();
    fs::write(root.join("unknown"), b"must not be blessed").unwrap();
    fs::write(parent.join("image-version"), "older-launcher").unwrap();
    root
}

#[test]
fn legacy_unsealed_cache_is_refetched_verified_and_prepared_for_boot() {
    for pinned_digest in [false, true] {
        let parent = super::tests::scratch();
        let root = legacy_cache(&parent);
        assert!(verify_rootfs(&root)
            .unwrap_err()
            .to_string()
            .contains("run `saturn update`"));
        let registry = Registry::new(None);
        let image = registry.image(pinned_digest);
        let client = registry.client();
        prepare_rootfs_with(&image, &root, &parent.join("image-version"), |r, d, v| {
            pull_and_unpack_with_client(r, d, v, &client)
        })
        .unwrap();
        assert_eq!(fs::read(root.join("etc/hello")).unwrap(), b"verified");
        assert!(!root.join("unknown").exists());
        assert!(!root.join("obsolete").exists());
        assert!(root.join("data").is_dir());
        assert_eq!(
            fs::read_to_string(parent.join("image-version")).unwrap(),
            "fixture"
        );
        verify_rootfs(&root).unwrap();
        let requests = registry.requests.lock().unwrap().clone();
        let manifests: Vec<_> = requests
            .iter()
            .filter(|p| p.contains("/manifests/"))
            .collect();
        let expected = if pinned_digest {
            registry.manifest_digest.as_str()
        } else {
            "pinned"
        };
        assert_eq!(
            manifests,
            [&format!("/v2/fixture/tenant/manifests/{expected}")]
        );
        let layers: Vec<_> = requests
            .iter()
            .filter(|p| registry.layer_paths.contains(p))
            .cloned()
            .collect();
        assert_eq!(layers, registry.layer_paths);
        drop(registry);

        prepare_rootfs_with(
            "offline.invalid/explicit:other",
            &root,
            &parent.join("image-version"),
            |_, _, _| {
                panic!("a verified cache must retain offline reuse, even with an explicit image")
            },
        )
        .unwrap();
        let mut cfg = crate::config::Config::resolve(
            &parent,
            &parent.join("config"),
            &parent,
            Some(&parent.join("run")),
            |_| None,
        )
        .unwrap();
        cfg.codex_oauth = false;
        crate::commands::check_source_trust(&cfg).unwrap();
        let secrets = crate::secrets::Secrets::ensure(&cfg.secrets_file).unwrap();
        let spec = crate::commands::build_vm_spec(&cfg, &secrets, &root);
        assert_eq!(spec.rootfs, root);
        fs::remove_dir_all(parent).unwrap();
    }
}

#[test]
fn changed_or_malformed_cache_is_refreshed_instead_of_resealed() {
    for change in ["bytes", "seal", "data"] {
        let parent = super::tests::scratch();
        let root = legacy_cache(&parent);
        stage_data_mountpoint(&root).unwrap();
        seal_rootfs(&root).unwrap();
        match change {
            "bytes" => fs::write(root.join("etc/hello"), b"changed").unwrap(),
            "seal" => fs::write(parent.join("rootfs-seal.json"), b"malformed").unwrap(),
            "data" => fs::remove_dir(root.join("data")).unwrap(),
            _ => unreachable!(),
        }
        let registry = Registry::new(None);
        let client = registry.client();
        prepare_rootfs_with(
            &registry.image(false),
            &root,
            &parent.join("image-version"),
            |r, d, v| pull_and_unpack_with_client(r, d, v, &client),
        )
        .unwrap();
        assert_eq!(fs::read(root.join("etc/hello")).unwrap(), b"verified");
        verify_rootfs(&root).unwrap();
        fs::remove_dir_all(parent).unwrap();
    }
}

#[test]
fn failed_refresh_is_bounded_and_never_seals_or_boots_partial_bytes() {
    for failure in [
        "manifest",
        "manifest-digest",
        "digest",
        "truncated",
        "offline",
    ] {
        let parent = super::tests::scratch();
        let root = legacy_cache(&parent);
        seal_rootfs(&root).unwrap();
        fs::write(root.join("unknown"), b"changed").unwrap();
        let registry = Registry::new(Some(failure));
        let image = registry.image(failure == "manifest-digest");
        let client = registry.client();
        if failure == "offline" {
            drop(registry);
        }
        let mut attempts = 0;
        let error = prepare_rootfs_with(&image, &root, &parent.join("image-version"), |r, d, v| {
            attempts += 1;
            pull_and_unpack_with_client(r, d, v, &client)
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        let message = format!("{error:#}");
        assert!(message.contains("refreshing image"), "{message}");
        if failure.contains("digest") || failure == "truncated" {
            assert!(message.to_lowercase().contains("digest"), "{message}");
        }
        assert!(!root.exists(), "{failure}");
        assert!(!parent.join("rootfs-seal.json").exists(), "{failure}");
        assert!(!parent.join("image-version").exists(), "{failure}");
        assert!(verify_rootfs(&root).is_err());
        fs::remove_dir_all(parent).unwrap();
    }
}

#[test]
fn first_boot_pulls_and_verifies_an_absent_or_empty_cache() {
    for empty in [false, true] {
        let parent = super::tests::scratch();
        let root = parent.join("rootfs");
        if empty {
            fs::create_dir(&root).unwrap();
        }
        let registry = Registry::new(None);
        let client = registry.client();
        prepare_rootfs_with(
            &registry.image(false),
            &root,
            &parent.join("image-version"),
            |r, d, v| pull_and_unpack_with_client(r, d, v, &client),
        )
        .unwrap();
        verify_rootfs(&root).unwrap();
        assert_eq!(fs::read(root.join("etc/hello")).unwrap(), b"verified");
        fs::remove_dir_all(parent).unwrap();
    }
}

#[test]
fn successful_pull_result_still_requires_a_valid_seal_before_boot() {
    let parent = super::tests::scratch();
    let root = legacy_cache(&parent);
    let mut attempts = 0;
    let error = prepare_rootfs_with(
        "fixture:explicit",
        &root,
        &parent.join("image-version"),
        |_, _, _| {
            attempts += 1;
            Ok(("not actually sealed".into(), Default::default()))
        },
    )
    .unwrap_err();
    assert_eq!(attempts, 1);
    assert!(error.to_string().contains("verifying refreshed image"));
    assert!(!parent.join("rootfs-seal.json").exists());
    assert_eq!(fs::read(root.join("etc/hello")).unwrap(), b"legacy bytes");
    fs::remove_dir_all(parent).unwrap();
}
