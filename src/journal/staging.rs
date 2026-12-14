//! Streaming local media staging and content-addressed staged file access.

use crate::{
    custody::{scratch, RepairRequest},
    model::validate_hash,
    recovery::{transfer, Object},
};
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::Path;

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::schema::{now_unix_ms, sha256_hex, validate_non_empty};
use super::{sync_dir, Journal, StagedObject};

pub(super) const INTENT_SCHEMA: &str = "CREATE TABLE stage_intents(
    token TEXT PRIMARY KEY, observation_uid TEXT NOT NULL REFERENCES observations(observation_uid),
    slot TEXT NOT NULL, hash TEXT NOT NULL CHECK(length(hash)=64 AND hash NOT GLOB '*[^0-9a-f]*'), bytes INTEGER NOT NULL CHECK(bytes>=0),
    ready INTEGER NOT NULL CHECK(ready IN (0,1)), UNIQUE(observation_uid,slot)
) STRICT;";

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
        self.stage_resource(observation_uid, None, input)
    }

    /// Stage one declared resource. Only native attachment facts can omit the slot.
    pub fn stage_resource(
        &mut self,
        observation_uid: &str,
        slot: Option<&str>,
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
        let (file, meta) = open_regular_file(input, "attachment input")?;
        let (position, hash) = crate::vault::transfer_key(&fact, slot, meta.len())?;
        self.stage_stream(observation_uid, &position, &hash, meta.len(), file)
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
        ensure!(
            expected_len <= crate::transfer::MAX_OBJECT,
            "object exceeds delivery limit"
        );

        let _guard = self.staging_lock()?;
        self.replay_staging()?;
        ensure!(
            !self
                .conn
                .prepare("SELECT 1 FROM stage_intents LIMIT 1")?
                .exists([])?,
            "staging intent needs review before new reservations"
        );
        if let Some(existing) = self.object_obligation(observation_uid, slot)? {
            ensure!(
                existing
                    .object_sha256
                    .as_deref()
                    .is_none_or(|h| h == expected_hash),
                "staged digest mismatch for obligation {}",
                existing.obligation_id
            );
            ensure!(
                existing
                    .measured_byte_len
                    .or(existing.expected_byte_len)
                    .is_none_or(|n| n == expected_len),
                "staged length mismatch for obligation {}",
                existing.obligation_id
            );
        }

        // Serialize admission and intent creation with capture and policy
        // changes, then release SQLite before streaming any source bytes.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current_staged_bytes, limit_bytes, reserve): (u64, u64, u64) = tx.query_row(
            "SELECT staged_bytes,max_object_bytes,metadata_reserve_bytes FROM journal_metadata",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let remaining_budget = limit_bytes.saturating_sub(current_staged_bytes);
        let already_staged_len: Option<u64> = tx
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
                <= limit_bytes,
            "object space budget exceeded ({} + {} > {} bytes): pausing bulk media staging while preserving metadata/facts",
            current_staged_bytes,
            pre_additional,
            limit_bytes
        );

        let final_path = self.staged_dir.join(expected_hash);
        let token = Uuid::new_v4().simple().to_string();
        let temp = scratch(&self.staged_dir, &token)?;
        let existing = final_path.try_exists()? || final_path.is_symlink();
        super::space::admit_stage(
            &self.dir,
            &self.staged_dir,
            reserve,
            if existing { 0 } else { expected_len },
        )?;
        tx.execute(
            "INSERT INTO stage_intents VALUES(?,?,?,?,?,0)",
            params![token, observation_uid, slot, expected_hash, expected_len],
        )?;
        tx.commit()?;
        let mut created = false;
        let prepared = (|| -> Result<Object> {
            let dest = if existing {
                None
            } else {
                let scratch = File::create_new(&temp)?;
                created = true;
                Some(scratch)
            };
            let limit = if existing {
                u64::MAX
            } else {
                already_staged_len
                    .unwrap_or(remaining_budget)
                    .min(expected_len)
            };
            let output: Box<dyn Write + '_> = match &dest {
                Some(f) => Box::new(f),
                None => Box::new(std::io::sink()),
            };
            let mut writer = BoundedWriter::new(output, limit);
            let obj = match transfer(reader, &mut writer) {
                Ok(obj) => obj,
                Err(_) if writer.exceeded => bail!("object space budget exceeded"),
                Err(err) => return Err(err).context("failed to durably stage object bytes"),
            };
            ensure!(
                obj.hash == expected_hash,
                "attachment digest mismatch: claimed {expected_hash}, got {}",
                obj.hash
            );
            ensure!(obj.bytes == expected_len, "staged object length mismatch");
            if let Some(f) = &dest {
                f.sync_all()?;
                sync_dir(&self.staged_dir)?;
            } else {
                verify_staged_file(&final_path, &obj)?;
            }
            Ok(obj)
        })();
        let obj = match prepared {
            Err(err) => {
                if created && temp.is_file() && !temp.is_symlink() {
                    fs::remove_file(&temp)?;
                }
                self.conn.execute(
                    "DELETE FROM stage_intents WHERE token=? AND ready=0",
                    [&token],
                )?;
                return Err(err);
            }
            Ok(obj) => obj,
        };
        ensure!(
            self.conn
                .execute("UPDATE stage_intents SET ready=1 WHERE token=?", [&token])?
                == 1,
            "lost stage intent"
        );
        let obligation_id = self.finish_stage(&token, observation_uid, slot, &obj, false)?;
        Ok(StagedObject {
            obligation_id,
            observation_uid: observation_uid.to_string(),
            slot: slot.to_string(),
            object_sha256: obj.hash,
            byte_len: obj.bytes,
            staged_path: final_path.to_string_lossy().into_owned(),
        })
    }

    fn finish_stage(
        &mut self,
        token: &str,
        observation_uid: &str,
        slot: &str,
        obj: &Object,
        replay: bool,
    ) -> Result<String> {
        validate_hash(&obj.hash)?;
        let final_path = self.staged_dir.join(&obj.hash);
        let temp = scratch(&self.staged_dir, token)?;
        if replay && temp.try_exists()? {
            verify_staged_file(&temp, obj)?;
        }
        if !final_path.try_exists()? {
            ensure!(
                !temp.is_symlink() && temp.is_file(),
                "missing staged intent bytes"
            );
            fs::hard_link(&temp, &final_path)?;
        } else if replay || temp.try_exists()? {
            verify_staged_file(&final_path, obj)?;
        }
        sync_dir(&self.staged_dir)?;
        if temp.try_exists()? {
            fs::remove_file(temp)?;
            sync_dir(&self.staged_dir)?;
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_unix_ms();
        let measured_len_i64 = i64::try_from(obj.bytes)?;
        // Recheck identity, length and the shared budget under the write lock. A
        // concurrent declaration must not be overwritten by an unrelated file.
        let obligation_id: String = tx.query_row(
            "INSERT INTO object_obligations (
                obligation_id, observation_uid, slot, object_sha256, byte_len, state, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'staged', ?6, ?6)
             ON CONFLICT(observation_uid, slot) DO UPDATE SET
                object_sha256=excluded.object_sha256, byte_len=excluded.byte_len,
                state='staged', reason=NULL, updated_at_ms=CASE WHEN state='staged' THEN updated_at_ms ELSE ?6 END
             RETURNING obligation_id",
            params![format!("obj_{}", Uuid::new_v4().simple()), observation_uid, slot, obj.hash, measured_len_i64, now],
            |r| r.get(0),
        )?;
        ensure!(tx.execute("DELETE FROM stage_intents WHERE token=? AND ready=1 AND hash=? AND bytes=? AND observation_uid=? AND slot=?",params![token,obj.hash,obj.bytes,observation_uid,slot])?==1,"stage intent mismatch");
        tx.commit()?;
        Ok(obligation_id)
    }

    pub(super) fn staging_lock(&self) -> Result<File> {
        self.ensure_staged_dir()?;
        let guard = File::open(&self.staged_dir)?;
        guard.try_lock().context("staging is busy")?;
        Ok(guard)
    }

    pub(super) fn resume_staging(&mut self) -> Result<()> {
        if !self
            .conn
            .prepare("SELECT 1 FROM stage_intents LIMIT 1")?
            .exists([])?
        {
            return Ok(());
        }
        self.ensure_staged_dir()?;
        let guard = File::open(&self.staged_dir)?;
        match guard.try_lock() {
            Ok(()) => self.replay_staging(),
            Err(std::fs::TryLockError::WouldBlock) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    fn replay_staging(&mut self) -> Result<()> {
        // This lock excludes an active streaming writer or explicit reclamation.
        if !self
            .conn
            .prepare_cached("SELECT 1 FROM stage_intents LIMIT 1")?
            .exists([])?
        {
            return Ok(());
        }
        self.conn
            .execute("DELETE FROM stage_intents WHERE ready=0", [])?;
        let mut after = String::new();
        loop {
            let row = self
                .conn
                .query_row(
                    "SELECT token,observation_uid,slot,hash,bytes FROM stage_intents
                 WHERE token>? ORDER BY token LIMIT 1",
                    [&after],
                    |r| {
                        let obj = Object {
                            hash: r.get(3)?,
                            bytes: r.get(4)?,
                        };
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            obj,
                        ))
                    },
                )
                .optional()?;
            let Some((token, uid, slot, obj)) = row else {
                break;
            };
            if let Err(err) = self.finish_stage(&token, &uid, &slot, &obj, true) {
                eprintln!("Stage {token} requires review: {err:#}");
            }
            after = token;
        }
        Ok(())
    }
}

impl Journal {
    /// Returns only previously acknowledged bytes for the pinned archive. A repair
    /// never inserts, erases or transfers receipts to a different slot.
    pub fn repair_source(
        &self,
        request: &RepairRequest,
        destination: &str,
        incarnation: &str,
    ) -> Result<File> {
        ensure!(
            request.archive.uid == destination
                && request.archive.incarnation == incarnation
                && request.archive.account == self.account(),
            "repair destination mismatch"
        );
        self.check_destination(destination, incarnation)?;
        let obj = &request.object;
        validate_hash(&obj.hash)?;
        ensure!(self.conn.prepare("SELECT 1 FROM object_obligations o JOIN object_receipts r USING(obligation_id)
            JOIN receipts f ON f.destination=r.destination AND f.incarnation=r.incarnation AND f.observation_uid=o.observation_uid
            WHERE o.object_sha256=? AND o.byte_len=? AND o.state='staged' AND r.destination=? AND r.incarnation=?
            AND r.receipt_class='object_verified' AND f.receipt_class='fact_received' LIMIT 1")?.exists(params![obj.hash,obj.bytes,destination,incarnation])?,"no retained and confirmed repair source");
        let mut file = self.open_staged(&obj.hash, obj.bytes)?;
        ensure!(
            transfer(&mut file, std::io::sink())? == *obj,
            "damaged repair source"
        );
        file.rewind()?;
        Ok(file)
    }
}
