pub mod crypto;
pub mod dat;
pub mod error;
pub mod key_store;
pub mod pusher;
pub mod snapshot;
pub mod spool;
pub mod sync;
pub mod wechat_reader;

pub use crypto::{
    decrypt_db_to_file, decrypt_page, derive_enc_key, derive_mac_key, patch_wal_to_decrypted_db,
    read_db_salt, CryptoParams, SaltKeyCache,
};
pub use dat::{
    decrypt_dat, derive_v2_aes_key, detect_dat_format, detect_image_type, detect_xor_key,
    parse_wxgf, read_uin_from_account_dir, DatDecryptOptions, DatFormat, DecodedImage, ImageType,
    WxgfContent,
};
pub use error::CollectorError;
pub use key_store::{parse_hex_key, KeyStore};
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
