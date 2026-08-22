//! Lane-manifest publication — the write half of `lanes.mjs`
//! (`writeManifest`, `src/lanes.mjs:99-108`).
//!
//! A record references a lane only as `{codec_version, manifest_hash}` — an
//! engine that does not know a lane never has to parse it to preserve it.
//! The manifest itself is ONE canonical-JSON CAS object:
//! `canonicalBytes({lane, codec_version, payload})`.
//!
//! Registration-contract refusals on the write side (`lanes.mjs:30-68`):
//! - `lane/bad-name` — a lane needs a name;
//! - `lane/bad-codec-version` — an integer codec_version >= 1;
//! - `lane/bad-codec` and `lane/no-blob-refs` guard CODEC OBJECTS
//!   (encode/decode/blobRefs callables). This port's write side receives
//!   already-encoded payloads and takes no codec objects, so both refusals
//!   are structurally unreachable here: there is no absent codec or absent
//!   blobRefs declaration to refuse. The contract they enforce is carried
//!   by the read side's declared-empty discipline
//!   (`checkpoint_history::lanes::lane_blob_refs`).
//!
//! # Fresh-publish receipt proof (`PublishOptions.expected_content`)
//!
//! Manifest publication rides [`Publisher::publish_bytes`] ("blob" staging,
//! as in JS), whose options already carry the content expectation computed
//! BEFORE staging — `sha256_hex = sha256(bytes)` under the role-derived
//! `cas-object` budget sized to the payload — so every manifest receipt
//! certifies the PROMOTED bytes at their CAS address, never merely a name
//! (blocker-1 completeness; see publish.rs's `object_publish_options`).

use checkpoint_format::{canonical_bytes, CheckpointError, JsonObject, JsonValue};

use crate::publish::{PublishedReceipt, Publisher};

/// One lane's write-side registration facts (`register({name,
/// codecVersion})`, minus the codec object this port does not carry).
#[derive(Debug, Clone)]
pub struct LaneSpec {
    pub name: String,
    pub codec_version: i64,
}

impl LaneSpec {
    pub fn new(name: impl Into<String>, codec_version: i64) -> Self {
        LaneSpec {
            name: name.into(),
            codec_version,
        }
    }

    /// The registration checks that survive the typed shape
    /// (`lanes.mjs:31-38`).
    pub fn validate(&self) -> Result<(), CheckpointError> {
        if self.name.is_empty() {
            return Err(checkpoint_format::error::refusal(
                "lane/bad-name",
                "a lane needs a name",
                JsonObject::from([("name", JsonValue::Null)]),
            ));
        }
        if self.codec_version < 1 {
            return Err(checkpoint_format::error::refusal(
                "lane/bad-codec-version",
                format!("lane {} needs an integer codec_version >= 1", self.name),
                JsonObject::from([
                    ("name", JsonValue::from(self.name.as_str())),
                    ("codecVersion", JsonValue::Int(self.codec_version)),
                ]),
            ));
        }
        Ok(())
    }
}

/// The result of one manifest publication: the record-facing entry plus the
/// publication receipt.
#[derive(Debug, Clone)]
pub struct ManifestPublication {
    pub entry: JsonObject,
    pub receipt: PublishedReceipt,
}

/// Encode a lane payload into the CAS; returns the record-facing lane entry
/// (`writeManifest`, `src/lanes.mjs:99-108`). The manifest is canonical
/// bytes of `{lane, codec_version, payload}` stored as ONE whole object.
pub fn write_manifest(
    publisher: &Publisher,
    spec: &LaneSpec,
    payload: &JsonValue,
) -> Result<ManifestPublication, CheckpointError> {
    spec.validate()?;
    let manifest = JsonObject::from([
        ("lane", JsonValue::from(spec.name.as_str())),
        ("codec_version", JsonValue::Int(spec.codec_version)),
        ("payload", payload.clone()),
    ]);
    let bytes = canonical_bytes(&JsonValue::Object(manifest))?;
    // JS stages blobs under the "blob" label (putBytes' stagingPath arg).
    let receipt = publisher.publish_bytes("blob", &bytes)?;
    Ok(ManifestPublication {
        entry: JsonObject::from([
            ("codec_version", JsonValue::Int(spec.codec_version)),
            ("manifest_hash", JsonValue::from(receipt.hash.as_str())),
        ]),
        receipt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_fs::{ByteBudget, ContentExpectation, PublishOptions};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ckpt-store-manifest-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempRoot(path)
        }

        fn publisher(&self) -> Publisher {
            Publisher::open(&self.0).unwrap()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Persisted-bytes claim: the manifest object on disk is EXACTLY the
    /// canonical form of {codec_version, lane, payload}, addressable at its
    /// own sha256.
    #[test]
    fn manifest_object_is_canonical_bytes_of_the_pinned_shape() {
        let root = TempRoot::new("bytes");
        let pubr = root.publisher();
        let payload = JsonObject::from([("floors", JsonValue::Array(vec![]))]);
        let published = write_manifest(
            &pubr,
            &LaneSpec::new("state", 1),
            &JsonValue::Object(payload),
        )
        .unwrap();

        assert_eq!(
            published.entry.get("codec_version"),
            Some(&JsonValue::Int(1))
        );
        let hash = published
            .entry
            .get("manifest_hash")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(hash, published.receipt.hash.as_str());
        assert!(!published.receipt.deduped);

        let path = root.0.join(format!("objects/{}/{}", &hash[..2], hash));
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"{"codec_version":1,"lane":"state","payload":{"floors":[]}}"#
        );
    }

    #[test]
    fn registration_refusals_carry_exact_codes_and_details() {
        let root = TempRoot::new("refusals");
        let pubr = root.publisher();
        let err = write_manifest(&pubr, &LaneSpec::new("", 1), &JsonValue::Null).unwrap_err();
        assert_eq!(err.code, "lane/bad-name");
        assert_eq!(err.message, "a lane needs a name");

        let err = write_manifest(&pubr, &LaneSpec::new("files", 0), &JsonValue::Null).unwrap_err();
        assert_eq!(err.code, "lane/bad-codec-version");
        assert_eq!(
            err.message,
            "lane files needs an integer codec_version >= 1"
        );
        // camelCase detail key, byte-exact with lanes.mjs:33.
        assert_eq!(err.detail.get("codecVersion"), Some(&JsonValue::Int(0)));
        // Nothing was written for either refusal.
        assert!(!root.0.join("objects").exists());
    }

    /// BLOCKER-1 COMPLETENESS (lane manifests): with the exact option shape
    /// `write_manifest` rides (`publish_bytes`' `expected_content` — sha256
    /// of the staged bytes under the role-derived `cas-object` budget), a
    /// final-name swap between the promotion rename and the verification
    /// refuses typed — no receipt is ever issued for attacker bytes at the
    /// manifest's CAS address.
    #[test]
    fn manifest_final_name_swapped_between_rename_and_verification_refuses() {
        use checkpoint_format::sha256_hex;
        use std::sync::Mutex;

        let root = TempRoot::new("swap");
        let pubr = root.publisher();

        let bytes: &[u8] = br#"{"codec_version":1,"lane":"state","payload":{}}"#;
        let expected_sha256 = sha256_hex(bytes);
        let shard_rel = "objects/2c";
        let final_name = "deadbeef";

        // The adversary replaces the just-renamed object with attacker
        // bytes, exactly in the rename-to-verification window.
        let final_path = root.0.join(shard_rel).join(final_name);
        let swap = Mutex::new(Some(final_path.clone()));
        let on_boundary = move |name: &str| {
            if name == "save:promoted" {
                let path = swap.lock().unwrap().take().expect("fired twice");
                std::fs::remove_file(&path).unwrap();
                std::fs::write(&path, b"attacker bytes").unwrap();
            }
        };
        let options = PublishOptions {
            fsync: true,
            on_boundary: Some(&on_boundary),
            on_pre_promote: None,
            expected_content: Some(ContentExpectation {
                sha256_hex: &expected_sha256,
                budget: ByteBudget::custom("cas-object", bytes.len() as u64),
            }),
        };

        let err = pubr
            .rooted()
            .stage_named_publication("tmp", "blob-probe.tmp", bytes, options)
            .unwrap()
            .promote(shard_rel, final_name, options)
            .unwrap_err();
        assert_eq!(err.code, "fs/promote-unverified", "{err}");
        match err.detail.get("reason") {
            Some(JsonValue::Str(reason)) => {
                assert!(
                    matches!(reason.as_str(), "identity" | "content"),
                    "{reason}"
                );
            }
            other => panic!("no machine-readable reason in {err}: {other:?}"),
        }
        assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
    }
}
