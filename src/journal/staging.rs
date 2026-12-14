//! Streaming local media staging and content-addressed staged file access.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::schema::{now_unix_ms, sha256_hex, validate_non_empty};
use super::{current_staged_object_bytes, sync_dir, Journal, StagedObject};

struct BoundedWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
    exceeded: bool,
}

impl<W> BoundedWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            written: 0,
            limit,
            exceeded: false,
        }
    }
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if (buf.len() as u64) > self.limit.saturating_sub(self.written) {
            self.exceeded = true;
            return Err(std::io::Error::other("object space budget exceeded"));
        }
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

fn open_regular_file(path: &Path, label: &str) -> Result<(File, fs::Metadata)> {
    let link_meta = fs::symlink_metadata(path)
        .with_context(|| format!("{label} not found at {}", path.display()))?;
    ensure!(
        !link_meta.file_type().is_symlink() && link_meta.file_type().is_file(),
        "{label} is not a regular file: {}",
        path.display()
    );
    let file = File::open(path)
        .with_context(|| format!("failed to open {label} at {}", path.display()))?;
    let open_meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {label} at {}", path.display()))?;
    ensure!(
        open_meta.file_type().is_file() && same_file(&link_meta, &open_meta),
        "{label} changed or is not a regular file: {}",
        path.display()
    );
    Ok((file, open_meta))
}

fn verify_staged_file(path: &Path, expected: &crate::recovery::Object) -> Result<()> {
    let (file, meta) = open_regular_file(path, "existing staged object")?;
    ensure!(
        meta.len() == expected.bytes,
        "corrupt existing staged object at {}: expected {} bytes, got {}",
        path.display(),
        expected.bytes,
        meta.len()
    );
    let actual = crate::recovery::transfer(file, std::io::sink())
        .with_context(|| format!("failed to verify existing staged object {}", path.display()))?;
    ensure!(
        actual == *expected,
        "corrupt existing staged object at {}",
        path.display()
    );
    Ok(())
}

impl Journal {
    /// Durably stages local object bytes before recording an independent object delivery obligation.
    ///
    /// Object obligations are acknowledged independently of fact receipts so slow or large media
    /// never blocks unrelated messages.
    pub fn stage_object(
        &mut self,
        observation_uid: &str,
        slot: &str,
        bytes: &[u8],
    ) -> Result<StagedObject> {
        validate_non_empty("observation_uid", observation_uid)?;
        validate_non_empty("slot", slot)?;

        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM observations WHERE observation_uid = ?1",
                params![observation_uid],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            exists.is_some(),
            "unknown observation uid: {observation_uid}"
        );

        let sha = sha256_hex(bytes);
        self.stage_stream(observation_uid, slot, &sha, bytes.len() as u64, bytes)
    }

    /// Durably stages the local regular file referenced by a retained, non-rejected `attachment`
    /// observation after validating its JSON claim, current capture policy, and exact SHA-256 digest.
    pub fn stage_attachment(
        &mut self,
        observation_uid: &str,
        input: &Path,
    ) -> Result<StagedObject> {
        validate_non_empty("observation_uid", observation_uid)?;

        type AttachmentRow = (String, String, String, i64, i64, i64, i64, Option<Vec<u8>>);
        let row: Option<AttachmentRow> = self
            .conn
            .query_row(
                "SELECT o.generation, o.relation, o.local_key, o.record_seq,
                        o.observed_at_ms, o.retained, o.rejected, p.bytes
                   FROM observations o
                   LEFT JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.observation_uid = ?1",
                params![observation_uid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;

        let (
            generation,
            relation,
            local_key,
            record_seq,
            observed_at_ms,
            retained,
            rejected,
            payload_bytes,
        ) = row.ok_or_else(|| anyhow!("unknown observation uid: {observation_uid}"))?;

        ensure!(
            retained != 0,
            "cannot stage attachment for compacted observation: {observation_uid}"
        );
        ensure!(
            rejected == 0,
            "cannot stage attachment for rejected observation: {observation_uid}"
        );
        ensure!(
            relation == "attachment",
            "observation {observation_uid} has relation `{relation}`, expected `attachment`"
        );
        ensure!(
            !self.capture_policy.is_relation_excluded(&relation),
            "cannot stage attachment: relation `{relation}` is excluded by capture policy"
        );

        let payload_bytes = payload_bytes
            .ok_or_else(|| anyhow!("missing retained payload for observation {observation_uid}"))?;
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes)
            .with_context(|| format!("invalid JSON payload for observation {observation_uid}"))?;
        ensure!(
            payload.is_object(),
            "attachment observation payload must be a JSON object"
        );

        let fact = crate::archive::Fact {
            uid: observation_uid.to_string(),
            account: self.account.clone(),
            producer: self.producer.clone(),
            generation,
            stream: relation,
            record: local_key,
            version: record_seq,
            observed: observed_at_ms,
            payload,
        };
        let attachment: crate::model::Attachment = match crate::model::Claim::parse(&fact)
            .with_context(|| format!("invalid attachment claim in observation {observation_uid}"))?
        {
            crate::model::Claim::Attachment(a) => a,
            _ => bail!("observation {observation_uid} did not parse as an attachment claim"),
        };

        let (file, meta) = open_regular_file(input, "attachment input")?;
        self.stage_stream(
            observation_uid,
            &attachment.slot,
            &attachment.hash,
            meta.len(),
            file,
        )
    }

    /// Opens a staged local object for reading after validating its hash format, non-symlink
    /// regular file path, and expected byte length without re-hashing the whole file.
    pub(crate) fn open_staged(&self, hash: &str, bytes: u64) -> Result<File> {
        crate::model::validate_hash(hash)?;

        let dir_meta = fs::symlink_metadata(&self.staged_dir).with_context(|| {
            format!(
                "staged directory not found at {}",
                self.staged_dir.display()
            )
        })?;
        ensure!(
            !dir_meta.file_type().is_symlink() && dir_meta.file_type().is_dir(),
            "staged directory is not a regular directory: {}",
            self.staged_dir.display()
        );

        let path = self.staged_dir.join(hash);
        ensure!(
            path.parent() == Some(self.staged_dir.as_path())
                && path.file_name().and_then(|n| n.to_str()) == Some(hash),
            "invalid staged object path for {hash}"
        );

        let (file, meta) = open_regular_file(&path, "staged object")?;
        ensure!(
            meta.len() == bytes,
            "staged object length mismatch for {hash}: expected {bytes}, got {}",
            meta.len()
        );
        Ok(file)
    }

    pub(super) fn verify_staged_for_audit(&self, hash: &str, expected_len: u64) -> Result<()> {
        let file = self.open_staged(hash, expected_len)?;
        let actual = crate::recovery::transfer(file, std::io::sink())
            .with_context(|| format!("failed to verify staged object {hash}"))?;
        ensure!(
            actual.hash == hash && actual.bytes == expected_len,
            "digest/length mismatch on disk"
        );
        Ok(())
    }

    fn ensure_staged_dir(&self) -> Result<()> {
        match fs::symlink_metadata(&self.staged_dir) {
            Ok(meta) => {
                ensure!(
                    !meta.file_type().is_symlink() && meta.file_type().is_dir(),
                    "staged directory is not a regular directory: {}",
                    self.staged_dir.display()
                );
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.staged_dir).with_context(|| {
                    format!("failed to create staged dir {}", self.staged_dir.display())
                })?;
                sync_dir(&self.dir)?;
                sync_dir(&self.staged_dir)?;
                Ok(())
            }
            Err(err) => Err(err).with_context(|| {
                format!("failed to inspect staged dir {}", self.staged_dir.display())
            }),
        }
    }

    fn stage_stream(
        &mut self,
        observation_uid: &str,
        slot: &str,
        expected_hash: &str,
        expected_len: u64,
        reader: impl Read,
    ) -> Result<StagedObject> {
        crate::model::validate_hash(expected_hash)?;

        let current_staged_bytes = current_staged_object_bytes(&self.conn)?;
        let remaining_budget = self
            .space_budget
            .max_object_bytes
            .saturating_sub(current_staged_bytes);
        let already_staged_len: Option<u64> = self
            .conn
            .query_row(
                "SELECT byte_len
                   FROM object_obligations
                  WHERE object_sha256 = ?1 AND state = 'staged'
                  LIMIT 1",
                params![expected_hash],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|len| u64::try_from(len).context("negative staged byte_len"))
            .transpose()?;

        let pre_additional = if already_staged_len.is_some() {
            0
        } else {
            expected_len
        };
        ensure!(
            current_staged_bytes.saturating_add(pre_additional)
                <= self.space_budget.max_object_bytes,
            "object space budget exceeded ({} + {} > {} bytes): pausing bulk media staging while preserving metadata/facts",
            current_staged_bytes,
            pre_additional,
            self.space_budget.max_object_bytes
        );

        let final_path = self.staged_dir.join(expected_hash);
        let obj = if fs::symlink_metadata(&final_path).is_ok() {
            self.ensure_staged_dir()?;
            let limit = if already_staged_len.is_some() {
                u64::MAX
            } else {
                remaining_budget
            };
            let mut sink = BoundedWriter::new(std::io::sink(), limit);
            let obj = match crate::recovery::transfer(reader, &mut sink) {
                Ok(obj) => obj,
                Err(_) if sink.exceeded => bail!(
                    "object space budget exceeded ({} + >{} > {} bytes): pausing bulk media staging while preserving metadata/facts",
                    current_staged_bytes,
                    limit,
                    self.space_budget.max_object_bytes
                ),
                Err(err) => return Err(err).context("failed to verify staged object input"),
            };
            ensure!(
                obj.hash == expected_hash,
                "attachment digest mismatch: claimed {expected_hash}, got {}",
                obj.hash
            );
            verify_staged_file(&final_path, &obj)?;
            obj
        } else {
            self.ensure_staged_dir()?;
            let write_limit = already_staged_len.unwrap_or(remaining_budget);
            let tmp = tempfile::Builder::new()
                .prefix(".tmp_")
                .tempfile_in(&self.staged_dir)
                .with_context(|| {
                    format!(
                        "failed to create temporary staged file in {}",
                        self.staged_dir.display()
                    )
                })?;

            let mut writer = BoundedWriter::new(tmp.as_file(), write_limit);
            let obj = match crate::recovery::transfer(reader, &mut writer) {
                Ok(obj) => obj,
                Err(_) if writer.exceeded => bail!(
                    "object space budget exceeded ({} + >{} > {} bytes): pausing bulk media staging while preserving metadata/facts",
                    current_staged_bytes,
                    write_limit,
                    self.space_budget.max_object_bytes
                ),
                Err(err) => return Err(err).context("failed to durably stage object bytes"),
            };
            ensure!(
                obj.hash == expected_hash,
                "attachment digest mismatch: claimed {expected_hash}, got {}",
                obj.hash
            );

            tmp.as_file()
                .sync_all()
                .context("failed to sync staged object file")?;
            let meta = tmp.as_file().metadata()?;
            ensure!(
                meta.len() == obj.bytes,
                "staged object length mismatch: expected {}, wrote {}",
                obj.bytes,
                meta.len()
            );

            match tmp.persist_noclobber(&final_path) {
                Ok(_) => sync_dir(&self.staged_dir)?,
                Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    drop(err.file);
                    verify_staged_file(&final_path, &obj)?;
                }
                Err(err) => {
                    return Err(err.error).with_context(|| {
                        format!(
                            "failed to atomically publish staged object {}",
                            final_path.display()
                        )
                    });
                }
            }
            obj
        };

        // Leave any published content-addressed file intact if the DB transaction fails;
        // explicit reclaim/audit handles unreferenced files without risking active obligations.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let obligation_id = if let Some((existing_id, existing_len)) = tx
            .query_row(
                "SELECT obligation_id, byte_len
                   FROM object_obligations
                  WHERE observation_uid = ?1
                    AND slot = ?2
                    AND object_sha256 = ?3
                    AND state = 'staged'
                  ORDER BY created_at_ms ASC, obligation_id ASC
                  LIMIT 1",
                params![observation_uid, slot, obj.hash],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
        {
            ensure!(
                u64::try_from(existing_len).ok() == Some(obj.bytes),
                "existing staged obligation {existing_id} length mismatch: expected {}, got {existing_len}",
                obj.bytes
            );
            existing_id
        } else {
            let tx_already_staged = tx
                .query_row(
                    "SELECT 1 FROM object_obligations WHERE object_sha256 = ?1 AND state = 'staged' LIMIT 1",
                    params![obj.hash],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
                .is_some();
            let tx_staged_bytes = current_staged_object_bytes(&tx)?;
            let tx_additional = if tx_already_staged { 0 } else { obj.bytes };
            ensure!(
                tx_staged_bytes.saturating_add(tx_additional)
                    <= self.space_budget.max_object_bytes,
                "object space budget exceeded ({} + {} > {} bytes): pausing bulk media staging while preserving metadata/facts",
                tx_staged_bytes,
                tx_additional,
                self.space_budget.max_object_bytes
            );

            let obligation_id = format!("obj_{}", Uuid::new_v4().simple());
            let now = now_unix_ms();
            tx.execute(
                "INSERT INTO object_obligations (
                    obligation_id, observation_uid, slot, object_sha256, byte_len,
                    state, reason, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'staged', NULL, ?6, ?6)",
                params![
                    obligation_id,
                    observation_uid,
                    slot,
                    obj.hash,
                    i64::try_from(obj.bytes)?,
                    now,
                ],
            )?;
            obligation_id
        };
        tx.commit()?;

        Ok(StagedObject {
            obligation_id,
            observation_uid: observation_uid.to_string(),
            slot: slot.to_string(),
            object_sha256: obj.hash,
            byte_len: obj.bytes,
            staged_path: final_path.to_string_lossy().into_owned(),
        })
    }
}
