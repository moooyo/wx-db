use anyhow::Result;
use rusqlite::Connection;
use std::fs;
use wx_db::Archive;

#[test]
fn unsealed_replay_handles_each_durable_boundary_without_publish() -> Result<()> {
    for phase in 0..4 {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("a");
        drop(Archive::init(&root, "acct")?);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let pending = root.join("pending");
        let suspect = root.join("suspect");
        fs::create_dir(&pending)?;
        fs::create_dir(&suspect)?;
        let temp = pending.join(format!("{token}.tmp"));
        let saved = suspect.join(format!("unsealed-{token}"));
        Connection::open(root.join("archive.db"))?.execute(
            "INSERT INTO install_intents(token,source) VALUES(?,'put')",
            [&token],
        )?;
        if phase > 0 {
            fs::write(&temp, b"preserve")?;
        }
        if phase >= 2 {
            fs::hard_link(&temp, &saved)?;
        }
        if phase == 3 {
            fs::remove_file(&temp)?;
        }
        for _ in 0..2 {
            let a = Archive::open(&root)?;
            assert_eq!(a.pending_installs()?, 0);
            assert_eq!(a.object_revision()?, 0);
            assert!(!temp.exists());
            let report = a.custody()?;
            assert!(report.clean());
            assert_eq!(report.interrupted_inputs, u64::from(phase > 0));
            if phase > 0 {
                assert_eq!(fs::read(&saved)?, b"preserve");
            }
        }
    }
    Ok(())
}

#[test]
fn conflicting_name_or_link_leaves_both_inputs_and_intent_untouched() -> Result<()> {
    for link in [true, false] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("a");
        drop(Archive::init(&root, "acct")?);
        let token = uuid::Uuid::new_v4().simple().to_string();
        fs::create_dir(root.join("pending"))?;
        fs::create_dir(root.join("suspect"))?;
        let temp = root.join("pending").join(format!("{token}.tmp"));
        let saved = root.join("suspect").join(format!("unsealed-{token}"));
        fs::write(&saved, b"other")?;
        if link {
            std::os::unix::fs::symlink(&saved, &temp)?;
        } else {
            fs::write(&temp, b"partial")?;
        }
        Connection::open(root.join("archive.db"))?.execute(
            "INSERT INTO install_intents(token,source) VALUES(?,'put')",
            [&token],
        )?;
        let a = Archive::open(&root)?;
        assert_eq!(a.pending_installs()?, 1);
        assert_eq!(fs::read(saved)?, b"other");
        if link {
            assert!(temp.is_symlink());
        } else {
            assert_eq!(fs::read(temp)?, b"partial");
        }
        assert!(a.backup(&tmp.path().join("bundle")).is_err());
    }
    Ok(())
}
