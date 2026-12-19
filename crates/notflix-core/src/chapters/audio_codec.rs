//! Pure-Rust container audio codec inspection for MP4/M4V/MOV (`stsd`) and
//! MKV/WebM (`Tracks` / `CodecID`).

use std::io::{Cursor, Read, Seek, SeekFrom};

use serde::{Deserialize, Serialize};

use super::mkv::{
    be_bytes_to_u64, find_seek_target_offset, read_ebml_vint_file, skip_ebml_header,
    EbmlElementIter, EBML_CLUSTER_ID, EBML_SEEKHEAD_ID, EBML_SEGMENT_ID, MAX_SEEKHEAD_BLOB_BYTES,
    MAX_TOP_LEVEL_ELEMENTS,
};
use super::mp4::{find_all_mp4_boxes, find_mp4_box};
use super::read_up_to;

const EBML_TRACKS_ID: u64 = 0x1654_ae6b;
const EBML_TRACKS_ID_BYTES: &[u8] = &[0x16, 0x54, 0xae, 0x6b];
const EBML_TRACK_ENTRY_ID: u64 = 0xae;
const EBML_TRACK_TYPE_ID: u64 = 0x83;
const EBML_CODEC_ID: u64 = 0x86;
const EBML_AUDIO_TRACK_TYPE: u64 = 2;

const MAX_TRACKS_BLOB_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STSD_BLOB_BYTES: u64 = 256 * 1024;
const MAX_HDLR_BLOB_BYTES: u64 = 4096;

/// An audio track discovered inside a media container header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectedAudioTrack {
    pub codec: String,
    pub browser_compatible: bool,
}

fn classify_mkv_codec_id(raw_id: &str) -> Option<InspectedAudioTrack> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let (codec, compat) = if upper == "A_AC3" || upper.starts_with("A_AC3/") {
        ("ac3", false)
    } else if upper == "A_EAC3" || upper.starts_with("A_EAC3/") {
        ("eac3", false)
    } else if upper == "A_DTS" || upper.starts_with("A_DTS/") {
        ("dts", false)
    } else if upper == "A_TRUEHD" || upper.starts_with("A_TRUEHD/") {
        ("truehd", false)
    } else if upper == "A_MLP" || upper.starts_with("A_MLP/") {
        ("mlp", false)
    } else if upper == "A_AAC" || upper.starts_with("A_AAC/") {
        ("aac", true)
    } else if upper == "A_OPUS" || upper.starts_with("A_OPUS/") {
        ("opus", true)
    } else if upper == "A_VORBIS" || upper.starts_with("A_VORBIS/") {
        ("vorbis", true)
    } else if upper == "A_MPEG/L3" || upper == "A_MP3" {
        ("mp3", true)
    } else if upper == "A_FLAC" || upper.starts_with("A_FLAC/") {
        ("flac", true)
    } else {
        let rest = upper.strip_prefix("A_")?;
        let low = rest.to_ascii_lowercase();
        let compat = !matches!(low.as_str(), "ac3" | "eac3" | "dts" | "mlp" | "truehd");
        return Some(InspectedAudioTrack {
            codec: low,
            browser_compatible: compat,
        });
    };

    Some(InspectedAudioTrack {
        codec: codec.to_string(),
        browser_compatible: compat,
    })
}

fn parse_mkv_tracks_blob(blob: &[u8]) -> Vec<InspectedAudioTrack> {
    let mut tracks = Vec::new();
    for (eid, payload) in EbmlElementIter::new(blob) {
        if eid != EBML_TRACK_ENTRY_ID {
            continue;
        }
        let mut track_type: Option<u64> = None;
        let mut codec_id: Option<String> = None;
        for (fid, fval) in EbmlElementIter::new(payload) {
            if fid == EBML_TRACK_TYPE_ID {
                track_type = be_bytes_to_u64(fval);
            } else if fid == EBML_CODEC_ID && codec_id.is_none() {
                codec_id = Some(String::from_utf8_lossy(fval).into_owned());
            }
        }
        if track_type == Some(EBML_AUDIO_TRACK_TYPE) {
            if let Some(id) = codec_id {
                if let Some(track) = classify_mkv_codec_id(&id) {
                    tracks.push(track);
                }
            }
        }
    }
    tracks
}

fn inspect_mkv_audio_codecs<R: Read + Seek>(
    fp: &mut R,
    file_size: u64,
) -> std::io::Result<Vec<InspectedAudioTrack>> {
    fp.seek(SeekFrom::Start(0))?;
    if !skip_ebml_header(fp, file_size)? {
        return Ok(Vec::new());
    }

    let (seg_id, _) = read_ebml_vint_file(fp, true);
    if seg_id != Some(EBML_SEGMENT_ID) {
        return Ok(Vec::new());
    }
    let (seg_size, _) = read_ebml_vint_file(fp, false);
    let seg_data_start = fp.stream_position()?;
    let seg_end = match seg_size {
        Some(sz) => seg_data_start
            .checked_add(sz)
            .map_or(file_size, |e| e.min(file_size)),
        None => file_size,
    };

    let mut tracks_offset: Option<u64> = None;
    let mut scanned = 0usize;
    while fp.stream_position()? < seg_end && scanned < MAX_TOP_LEVEL_ELEMENTS {
        scanned += 1;
        let (eid_opt, _) = read_ebml_vint_file(fp, true);
        let Some(eid) = eid_opt else {
            break;
        };
        let (size_opt, _) = read_ebml_vint_file(fp, false);
        let elem_start = fp.stream_position()?;

        if eid == EBML_TRACKS_ID {
            if let Some(sz) = size_opt.filter(|&sz| sz <= MAX_TRACKS_BLOB_BYTES) {
                let blob = read_up_to(fp, sz as usize)?;
                return Ok(parse_mkv_tracks_blob(&blob));
            }
        }

        if eid == EBML_SEEKHEAD_ID {
            if let Some(sz) = size_opt.filter(|&sz| sz <= MAX_SEEKHEAD_BLOB_BYTES) {
                let blob = read_up_to(fp, sz as usize)?;
                if let Some(found) =
                    find_seek_target_offset(&blob, seg_data_start, EBML_TRACKS_ID_BYTES)
                {
                    tracks_offset = Some(found);
                }
                if let Some(off) = tracks_offset {
                    if off < file_size {
                        fp.seek(SeekFrom::Start(off))?;
                        let (tid, _) = read_ebml_vint_file(fp, true);
                        let (tsize, _) = read_ebml_vint_file(fp, false);
                        if tid == Some(EBML_TRACKS_ID) {
                            if let Some(tsz) = tsize.filter(|&tsz| tsz <= MAX_TRACKS_BLOB_BYTES) {
                                let tblob = read_up_to(fp, tsz as usize)?;
                                return Ok(parse_mkv_tracks_blob(&tblob));
                            }
                        }
                        let Some(next_pos) = elem_start.checked_add(sz) else {
                            break;
                        };
                        fp.seek(SeekFrom::Start(next_pos))?;
                        continue;
                    }
                }
                continue;
            }
        }

        let Some(sz) = size_opt else {
            break;
        };
        if eid == EBML_CLUSTER_ID && tracks_offset.is_none() {
            break;
        }
        let Some(next_pos) = elem_start.checked_add(sz) else {
            break;
        };
        fp.seek(SeekFrom::Start(next_pos))?;
    }

    Ok(Vec::new())
}

fn classify_mp4_audio_fourcc(fourcc: &[u8; 4]) -> Option<InspectedAudioTrack> {
    let lower = [
        fourcc[0].to_ascii_lowercase(),
        fourcc[1].to_ascii_lowercase(),
        fourcc[2].to_ascii_lowercase(),
        fourcc[3].to_ascii_lowercase(),
    ];
    let (codec, compat) = match &lower {
        b"ac-3" | b"ac3 " => ("ac-3", false),
        b"ec-3" | b"eac3" => ("ec-3", false),
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" | b"dts+" | b"dts " => ("dts", false),
        b"mlpa" | b"mlp " => ("mlp", false),
        b"trhd" => ("truehd", false),
        b"mp4a" => ("aac", true),
        b"opus" => ("opus", true),
        b"vorb" => ("vorbis", true),
        b".mp3" | b"mp3 " => ("mp3", true),
        b"flac" => ("flac", true),
        _ => return None,
    };

    Some(InspectedAudioTrack {
        codec: codec.to_string(),
        browser_compatible: compat,
    })
}

fn parse_mp4_stsd_audio_tracks(payload: &[u8]) -> Vec<InspectedAudioTrack> {
    if payload.len() < 8 {
        return Vec::new();
    }
    let entry_count = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let mut offset = 8usize;
    let mut out = Vec::new();
    for _ in 0..entry_count.min(64) {
        let Some(hdr_end) = offset.checked_add(8) else {
            break;
        };
        if hdr_end > payload.len() {
            break;
        }
        let size = u32::from_be_bytes([
            payload[offset],
            payload[offset + 1],
            payload[offset + 2],
            payload[offset + 3],
        ]) as usize;
        if size < 8 {
            break;
        }
        let Some(entry_end) = offset.checked_add(size) else {
            break;
        };
        if entry_end > payload.len() {
            break;
        }
        let fourcc: [u8; 4] = [
            payload[offset + 4],
            payload[offset + 5],
            payload[offset + 6],
            payload[offset + 7],
        ];
        if let Some(track) = classify_mp4_audio_fourcc(&fourcc) {
            out.push(track);
        }
        offset = entry_end;
    }
    out
}

fn inspect_mp4_audio_codecs<R: Read + Seek>(
    fp: &mut R,
    file_size: u64,
) -> std::io::Result<Vec<InspectedAudioTrack>> {
    fp.seek(SeekFrom::Start(0))?;
    let Some(moov) = find_mp4_box(fp, 0, file_size, b"moov") else {
        return Ok(Vec::new());
    };
    let mut tracks = Vec::new();
    for trak in find_all_mp4_boxes(fp, moov.0, moov.1, b"trak") {
        let Some(mdia) = find_mp4_box(fp, trak.0, trak.1, b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_mp4_box(fp, mdia.0, mdia.1, b"hdlr") else {
            continue;
        };
        let hdlr_len = hdlr.1.saturating_sub(hdlr.0);
        if !(12..=MAX_HDLR_BLOB_BYTES).contains(&hdlr_len) {
            continue;
        }
        fp.seek(SeekFrom::Start(hdlr.0))?;
        let hdlr_bytes = read_up_to(fp, 12)?;
        if hdlr_bytes.len() < 12 || &hdlr_bytes[8..12] != b"soun" {
            continue;
        }
        let Some(minf) = find_mp4_box(fp, mdia.0, mdia.1, b"minf") else {
            continue;
        };
        let Some(stbl) = find_mp4_box(fp, minf.0, minf.1, b"stbl") else {
            continue;
        };
        let Some(stsd) = find_mp4_box(fp, stbl.0, stbl.1, b"stsd") else {
            continue;
        };
        let stsd_len = stsd.1.saturating_sub(stsd.0);
        if stsd_len == 0 || stsd_len > MAX_STSD_BLOB_BYTES {
            continue;
        }
        fp.seek(SeekFrom::Start(stsd.0))?;
        let stsd_bytes = read_up_to(fp, stsd_len as usize)?;
        tracks.extend(parse_mp4_stsd_audio_tracks(&stsd_bytes));
    }
    Ok(tracks)
}

/// Inspect audio codec IDs from a seekable MKV/WebM or MP4/M4V/MOV reader.
pub fn inspect_audio_codecs_from_reader<R: Read + Seek>(
    fp: &mut R,
    file_size: u64,
    ext: &str,
) -> Vec<InspectedAudioTrack> {
    let bare = ext.trim().strip_prefix('.').unwrap_or(ext.trim());
    if bare.eq_ignore_ascii_case("mkv") || bare.eq_ignore_ascii_case("webm") {
        inspect_mkv_audio_codecs(fp, file_size).unwrap_or_default()
    } else if bare.eq_ignore_ascii_case("mp4")
        || bare.eq_ignore_ascii_case("m4v")
        || bare.eq_ignore_ascii_case("mov")
    {
        inspect_mp4_audio_codecs(fp, file_size).unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// Inspect audio codec IDs from raw container bytes (or a header slice).
pub fn inspect_audio_codecs_from_bytes(bytes: &[u8], ext: &str) -> Vec<InspectedAudioTrack> {
    let mut cursor = Cursor::new(bytes);
    inspect_audio_codecs_from_reader(&mut cursor, bytes.len() as u64, ext)
}
