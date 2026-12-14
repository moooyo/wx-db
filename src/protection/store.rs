//! Each file is independently readable with standard age. Only the final root
//! is a recovery point. Existing immutable members are never replaced.
use super::{Member, Ref, Root, MAX_ROOT};
use crate::{
    archive::{lock, new_dir},
    custody::sync,
    model::validate_hash,
    recovery::{independent, transfer, Object},
};
use age::{
    secrecy::{ExposeSecret, SecretString},
    x25519,
};
use anyhow::{ensure, Context, Result};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) struct Store {
    pub(super) progress: super::Progress,
    pub(super) budget: Option<crate::capacity::Budget>,
    base: PathBuf,
    key: x25519::Identity,
    locator: Hmac<Sha256>,
    _guard: File,
}

fn plain_file(path: &Path) -> Result<File> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected a regular repository file"
    );
    Ok(File::open(path)?)
}

fn subdir(base: &Path, component: &str, create: bool) -> Result<PathBuf> {
    let p = base.join(component);
    if create && !p.try_exists()? {
        fs::create_dir(&p)?;
        sync(base)?;
    }
    ensure!(
        fs::symlink_metadata(&p)?.is_dir(),
        "missing or linked repository directory"
    );
    Ok(p)
}

fn load_identity(path: &Path) -> Result<x25519::Identity> {
    let mut bytes = String::new();
    plain_file(path)?.take(16385).read_to_string(&mut bytes)?;
    let text = SecretString::from(bytes);
    ensure!(
        text.expose_secret().len() <= 16384,
        "oversized identity file"
    );
    let mut lines = text
        .expose_secret()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let first = lines.next().context("missing age identity")?;
    ensure!(
        lines.next().is_none(),
        "expected exactly one native age identity"
    );
    first
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid age identity"))
}

/// Long encryption, measurement and decryption passes may spend minutes on
/// one database member. Signal bytes consumed, not an idle timer tick.
struct Meter<'a, R> {
    input: R,
    progress: &'a super::Progress,
    bytes: u64,
}
impl<R: Read> Read for Meter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        self.bytes += n as u64;
        if self.bytes >= 8 * 1024 * 1024 {
            self.bytes %= 8 * 1024 * 1024;
            self.progress.advance()?;
        }
        Ok(n)
    }
}
impl super::Progress {
    fn meter<R: Read>(&self, input: R) -> Meter<'_, R> {
        Meter {
            input,
            progress: self,
            bytes: 0,
        }
    }
}

fn measure(file: &mut File, progress: &super::Progress) -> Result<Object> {
    file.rewind()?;
    let result = transfer(progress.meter(&mut *file), io::sink())?;
    file.rewind()?;
    Ok(result)
}

/// Feed the ciphertext digest while age authenticates the same stream. The
/// output only ever goes to private scratch until all checks have succeeded.
struct CipherReader {
    file: File,
    hash: Sha256,
    bytes: u64,
}
impl Read for CipherReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

impl Store {
    pub(super) fn open(base: &Path, identity: &Path, create: bool) -> Result<Self> {
        let key = load_identity(identity)?;
        if create && !base.try_exists()? {
            new_dir(base)?;
            sync(
                base.canonicalize()?
                    .parent()
                    .context("invalid repository parent")?,
            )?;
        }
        ensure!(
            fs::symlink_metadata(base)?.is_dir(),
            "invalid repository root"
        );
        independent(base, identity)?;
        // Encoding/decoding uses unnamed plaintext scratch files. A system
        // temporary directory inside the protected repository is never suitable.
        ensure!(
            !std::env::temp_dir()
                .canonicalize()?
                .starts_with(base.canonicalize()?),
            "use a scratch directory outside the repository"
        );
        let guard = lock(base).context("repository busy")?;
        let locator = Hmac::<Sha256>::new_from_slice(key.to_string().expose_secret().as_bytes())
            .expect("HMAC accepts any key size");
        let store = Self {
            budget: None,
            progress: Default::default(),
            locator,
            base: base.to_path_buf(),
            key,
            _guard: guard,
        };
        if create && fs::read_dir(base)?.next().is_none() {
            let mut marker = NamedTempFile::new_in(base)?;
            marker.write_all(store.id("repository", "", "").as_bytes())?;
            marker.as_file().sync_all()?;
            marker.persist_noclobber(base.join("repository"))?;
            sync(base)?;
        }
        if create {
            let mut bytes = Vec::new();
            plain_file(&base.join("repository"))?
                .take(65)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes == store.id("repository", "", "").as_bytes(),
                "wrong identity or unrelated repository"
            );
            subdir(base, "roots", true)?;
            subdir(base, "data", true)?;
        }
        Ok(store)
    }

    // Private, deterministic locators permit dedup within one archive and key.
    // Authentication on restore comes from the separately trusted point digest.
    fn id(&self, kind: &str, archive: &str, hash: &str) -> String {
        let mut mac = self.locator.clone();
        mac.update(b"wx-protected-2\0");
        for v in [kind, archive, hash] {
            mac.update(v.as_bytes());
            mac.update(&[0]);
        }
        hex::encode(mac.finalize().into_bytes())
    }

    fn path(&self, id: &str, create: bool) -> Result<PathBuf> {
        validate_hash(id)?;
        let data = subdir(&self.base, "data", create)?;
        let top = subdir(&data, &id[..2], create)?;
        let leaf = subdir(&top, &id[2..4], create)?;
        Ok(leaf.join(format!("{id}.age")))
    }

    fn encrypt(&self, dir: &Path, source: impl Read) -> Result<(NamedTempFile, Object, Object)> {
        let mut tmp = NamedTempFile::new_in(dir)?;
        let public = self.key.to_public();
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(&public as &dyn age::Recipient))?;
        let mut writer = encryptor.wrap_output(tmp.as_file_mut())?;
        let plain = transfer(self.progress.meter(source), &mut writer)?;
        writer.finish()?.sync_all()?;
        let cipher = measure(tmp.as_file_mut(), &self.progress)?;
        Ok((tmp, plain, cipher))
    }

    fn decrypt<'a>(&self, file: impl Read + 'a) -> Result<impl Read + 'a> {
        let reader = age::Decryptor::new_buffered(BufReader::new(file))?;
        Ok(reader.decrypt(std::iter::once(&self.key as &dyn age::Identity))?)
    }

    fn inspect(&self, file: File, bound: u64, output: impl Write) -> Result<(Object, Object)> {
        let size = file.metadata()?.len();
        ensure!(
            size <= bound.saturating_mul(2).saturating_add(16384),
            "oversized ciphertext"
        );
        let mut reader = CipherReader {
            file,
            hash: Sha256::new(),
            bytes: 0,
        };
        let plain = transfer(
            self.decrypt(self.progress.meter(&mut reader))?
                .take(bound.saturating_add(1)),
            output,
        )?;
        ensure!(
            plain.bytes <= bound && reader.bytes == size,
            "member length mismatch"
        );
        let cipher = Object {
            hash: hex::encode(reader.hash.finalize()),
            bytes: reader.bytes,
        };
        Ok((plain, cipher))
    }

    /// Verify both representations in a single pass, including authenticated EOF.
    pub(super) fn read(&self, r: &Ref, bound: u64, output: impl Write) -> Result<()> {
        ensure!(r.bytes <= bound, "member exceeds size limit");
        let file = plain_file(&self.path(&r.id, false)?)?;
        ensure!(
            file.metadata()?.len() == r.cipher.bytes,
            "encrypted length mismatch"
        );
        let (got, cipher) = self.inspect(file, r.bytes, output)?;
        ensure!(cipher == r.cipher, "ciphertext mismatch");
        ensure!(
            got.hash == r.hash && got.bytes == r.bytes,
            "decrypted member mismatch"
        );
        Ok(())
    }

    fn persist(&self, path: &Path, tmp: NamedTempFile) -> Result<()> {
        tmp.persist_noclobber(path)?;
        sync(path.parent().context("missing repository directory")?)
    }

    fn put(&self, id: String, expected: &Object, input: impl Read) -> Result<(Ref, bool)> {
        let path = self.path(&id, true)?;
        let exists = path.try_exists()?;
        let cipher = if exists {
            let (stored, cipher) = self.inspect(plain_file(&path)?, expected.bytes, io::sink())?;
            ensure!(stored == *expected, "existing repository member mismatch");
            cipher
        } else {
            let _space = self
                .budget
                .as_ref()
                .map(|b| {
                    b.acquire(
                        &self.base,
                        crate::capacity::Work::Maintenance,
                        expected
                            .bytes
                            .saturating_add(expected.bytes / 32)
                            .saturating_add(16384),
                    )
                })
                .transpose()?;
            let (tmp, plain, cipher) = self.encrypt(path.parent().unwrap(), input)?;
            ensure!(plain == *expected, "source member digest or size mismatch");
            self.persist(&path, tmp)?;
            cipher
        };
        let r = Ref {
            id,
            hash: expected.hash.clone(),
            bytes: expected.bytes,
            cipher,
        };
        if !exists {
            self.read(&r, r.bytes, io::sink())?;
        }
        Ok((r, !exists))
    }

    pub(super) fn metadata(&self, kind: &str, archive: &str, mut file: File) -> Result<Ref> {
        let expected = measure(&mut file, &self.progress)?;
        Ok(self
            .put(self.id(kind, archive, &expected.hash), &expected, file)?
            .0)
    }

    pub(super) fn segment(&self, archive: &str, bytes: &[u8]) -> Result<Ref> {
        let expected = transfer(bytes, io::sink())?;
        Ok(self
            .put(
                self.id("segment", archive, &expected.hash),
                &expected,
                bytes,
            )?
            .0)
    }

    pub(super) fn original(
        &self,
        archive: &str,
        revision: u64,
        obj: Object,
        mut source: File,
        document: bool,
    ) -> Result<(Member, bool)> {
        let raw = self.id("raw", archive, &obj.hash);
        let compressed = self.id("zstd", archive, &obj.hash);
        let mut codec = "raw";
        let (stored, created) = if self.path(&raw, true)?.try_exists()? {
            self.put(raw, &obj, source)?
        } else if document && obj.bytes >= 1024 {
            codec = "zstd";
            let path = self.path(&compressed, true)?;
            if path.try_exists()? {
                let (encoded, cipher) = self.inspect(plain_file(&path)?, obj.bytes, io::sink())?;
                ensure!(encoded.bytes < obj.bytes, "invalid stored length");
                (
                    Ref {
                        id: compressed,
                        hash: encoded.hash,
                        bytes: encoded.bytes,
                        cipher,
                    },
                    false,
                )
            } else {
                let mut temp = tempfile::tempfile()?;
                let mut encoder = zstd::Encoder::new(&mut temp, 6)?;
                ensure!(
                    transfer(self.progress.meter(&mut source), &mut encoder)? == obj,
                    "source document damaged"
                );
                encoder.finish()?;
                let encoded = measure(&mut temp, &self.progress)?;
                if encoded.bytes < obj.bytes {
                    self.put(compressed, &encoded, temp)?
                } else {
                    codec = "raw";
                    source.rewind()?;
                    self.put(raw, &obj, source)?
                }
            }
        } else {
            self.put(raw, &obj, source)?
        };
        let member = Member {
            revision,
            hash: obj.hash,
            bytes: obj.bytes,
            codec: codec.into(),
            stored,
        };
        if codec == "zstd" {
            self.decode(&member, io::sink())?;
        }
        Ok((member, created))
    }

    pub(super) fn decode(&self, m: &Member, mut output: impl Write) -> Result<()> {
        match m.codec.as_str() {
            "raw" => {
                ensure!(
                    m.stored.hash == m.hash && m.stored.bytes == m.bytes,
                    "raw member mismatch"
                );
                self.read(&m.stored, m.bytes, output)
            }
            "zstd" => {
                ensure!(m.stored.bytes < m.bytes, "invalid compressed size");
                let mut encoded = tempfile::tempfile()?;
                self.read(&m.stored, m.bytes, &mut encoded)?;
                encoded.rewind()?;
                let mut decoder = zstd::Decoder::new(encoded)?;
                decoder.window_log_max(25)?;
                let got = transfer(
                    self.progress.meter(decoder.take(m.bytes.saturating_add(1))),
                    &mut output,
                )?;
                ensure!(
                    got.hash == m.hash && got.bytes == m.bytes,
                    "decoded logical object mismatch"
                );
                Ok(())
            }
            _ => anyhow::bail!("unsupported encoding"),
        }
    }

    fn parse_root(&self, file: File, point: &str) -> Result<Root> {
        validate_hash(point)?;
        let mut f = file;
        ensure!(
            f.metadata()?.len() <= MAX_ROOT * 2 && measure(&mut f, &self.progress)?.hash == point,
            "incorrect root digest"
        );
        let mut bytes = Vec::new();
        self.decrypt(f)?
            .take(MAX_ROOT + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_ROOT, "oversized root");
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub(super) fn root(&self, point: &str) -> Result<Root> {
        validate_hash(point)?;
        let dir = subdir(&self.base, "roots", false)?;
        self.parse_root(plain_file(&dir.join(format!("{point}.age")))?, point)
    }

    pub(super) fn publish(&self, root: &Root) -> Result<String> {
        let dir = subdir(&self.base, "roots", false)?;
        let raw = serde_json::to_vec(root)?;
        let (tmp, _, cipher) = self.encrypt(&dir, raw.as_slice())?;
        ensure!(
            self.parse_root(tmp.reopen()?, &cipher.hash)? == *root,
            "root verification failed"
        );
        self.persist(&dir.join(format!("{}.age", cipher.hash)), tmp)?;
        Ok(cipher.hash)
    }
}
