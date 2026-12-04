//! 自作暗号プリミティブ。外部非依存化ロードマップの一環（`codec/deflate.rs` 等と同格）。
//!
//! 暗号化 pak (`pak.rs`) 専用: NPK1 が ChaCha20 (RFC 8439)、NPK2 が AES-256-CTR (`aes`)。
//! **MAC (Poly1305/GCM) は実装しない**（`pak.rs` のモジュール doc 参照: 脅威モデルは
//! カジュアルな抜き出しの抑止であり、改ざん耐性は各エントリの CRC32 が代替する）。

pub mod aes;
mod chacha20;

pub use chacha20::{apply_keystream, block};
