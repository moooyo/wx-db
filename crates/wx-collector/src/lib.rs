pub mod crypto;
pub mod daemon;
pub mod dat;
pub mod error;
pub mod key_store;
pub mod media_archive;
pub mod pusher;
pub mod snapshot;
pub mod spool;
pub mod sync;
pub mod wechat_reader;

pub use crypto::{
    decrypt_db_to_file, decrypt_page, derive_enc_key, derive_mac_key, patch_wal_to_decrypted_db,
    read_db_salt, CryptoParams, SaltKeyCache,
};
pub use daemon::{
    extract_account_to_spool, run_collector_daemon, run_standalone_sync_loop, start_db_watcher,
    CollectorDaemonConfig, DEFAULT_FALLBACK_INTERVAL, DEFAULT_WATCH_DEBOUNCE,
};
pub use dat::{
    decrypt_dat, derive_v2_aes_key, detect_dat_format, detect_image_type, detect_xor_key,
    parse_wxgf, read_uin_from_account_dir, DatDecryptOptions, DatFormat, DecodedImage, ImageType,
    WxgfContent,
};
pub use error::CollectorError;
pub use key_store::{parse_hex_key, KeyStore};
pub use media_archive::{
    archive_dat_image, build_enrichment_event, discover_attach_variants,
    extract_md5_from_packed_info_proto, extract_md5_from_resource_db, extract_voice_from_media_db,
    query_hardlink_entries, ArchivePolicy, ArchivedVariant, ExternalCliOcrEnricher,
    HardlinkMediaEntry, MacOsVisionOcrEnricher, MediaEnricher, WhisperCliAsrEnricher,
};
pub use pusher::{backoff_delay, HttpPusher, PushReport, PusherConfig};
pub use snapshot::{clone_and_decrypt_db, DecryptedSnapshot};
pub use spool::{
    CollectorCursor, CollectorSpool, PendingMediaRecord, SpoolEventInput, SpoolEventRecord,
    SpoolStats, DEFAULT_SPOOL_MAX_BYTES,
};
pub use sync::{sync_account_to_evidence, SyncOptions, SyncReport};
pub use wechat_reader::{
    decode_wechat_content, discover_wechat_accounts, discover_wechat_dbs, DbCategory,
    DiscoveredAccount, DiscoveredDb, WechatChatRoom, WechatContact, WechatSession,
};
