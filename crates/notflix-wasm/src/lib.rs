//! Post-quantum hybrid KEM (`ML-KEM-1024 + X25519`), Argon2id split-KDF,
//! and pure-Rust media intelligence WASM exports for Notflix.

mod crypto;
mod media;
#[cfg(test)]
mod tests;

pub use crypto::{
    derive_password_keys, generate_identity_keypair, hybrid_decapsulate, hybrid_encapsulate,
};
pub use media::{
    analyze_audio_pcm_8khz, analyze_visual_rgb24, build_poster_search_queries,
    convert_srt_to_vtt_bytes, detect_season_intros_and_outros, extract_chapters_from_bytes,
    inspect_audio_codecs_from_bytes, order_episode_paths, parse_subtitle_meta,
    pick_best_tvmaze_poster,
};
