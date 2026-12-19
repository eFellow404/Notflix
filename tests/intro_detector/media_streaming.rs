use std::fs;
use std::path::Path;

use axum::http::{header, StatusCode};
use http_body_util::BodyExt;

use notflix::media::{guess_video_mime, parse_range_header, stream_video_file};

#[test]
fn media_parse_range_header_cases() {
    // Empty header -> None
    assert_eq!(parse_range_header("", 1000), Ok(None));

    // Standard closed range
    assert_eq!(parse_range_header("bytes=0-99", 1000), Ok(Some((0, 99))));
    assert_eq!(
        parse_range_header("bytes=100-500", 1000),
        Ok(Some((100, 500)))
    );

    // Open-ended range
    assert_eq!(parse_range_header("bytes=100-", 1000), Ok(Some((100, 999))));
    assert_eq!(parse_range_header("bytes=0-", 1000), Ok(Some((0, 999))));

    // Clamped end beyond EOF
    assert_eq!(
        parse_range_header("bytes=900-5000", 1000),
        Ok(Some((900, 999)))
    );

    // Suffix byte range
    assert_eq!(parse_range_header("bytes=-500", 1000), Ok(Some((500, 999))));
    assert_eq!(parse_range_header("bytes=-2000", 1000), Ok(Some((0, 999))));

    // Multi-range takes first spec
    assert_eq!(
        parse_range_header("bytes=10-20, 30-40", 1000),
        Ok(Some((10, 20)))
    );

    // Invalid / unsatisfiable ranges
    assert!(parse_range_header("items=0-10", 1000).is_err());
    assert!(parse_range_header("bytes=abc-def", 1000).is_err());
    assert!(parse_range_header("bytes=-", 1000).is_err());
    assert!(parse_range_header("bytes=-0", 1000).is_err());
    assert!(parse_range_header("bytes=0-10", 0).is_err());
    assert!(parse_range_header("bytes=1000-", 1000).is_err());
    assert!(parse_range_header("bytes=500-400", 1000).is_err());
}

#[test]
fn media_guess_video_mime_types() {
    assert_eq!(guess_video_mime(Path::new("show.mp4")), "video/mp4");
    assert_eq!(guess_video_mime(Path::new("show.M4V")), "video/mp4");
    assert_eq!(guess_video_mime(Path::new("show.webm")), "video/webm");
    assert_eq!(guess_video_mime(Path::new("show.mkv")), "video/x-matroska");
    assert_eq!(guess_video_mime(Path::new("show.mov")), "video/quicktime");
    assert_eq!(guess_video_mime(Path::new("show.avi")), "video/x-msvideo");
    assert_eq!(guess_video_mime(Path::new("show.ogv")), "video/ogg");
    assert_eq!(guess_video_mime(Path::new("show.mpg")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.mpeg")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.vob")), "video/mpeg");
    assert_eq!(guess_video_mime(Path::new("show.ts")), "video/mp2t");
    assert_eq!(guess_video_mime(Path::new("show.m2ts")), "video/mp2t");
    assert_eq!(guess_video_mime(Path::new("show.wmv")), "video/x-ms-wmv");
    assert_eq!(guess_video_mime(Path::new("show.flv")), "video/x-flv");
    assert_eq!(
        guess_video_mime(Path::new("file.unknownextxyz")),
        "application/octet-stream"
    );
}

#[tokio::test]
async fn media_stream_video_file_responses() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let video_path = tmp.path().join("clip.mp4");
    let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
    fs::write(&video_path, payload).expect("write clip");

    // 200 OK full file
    let resp = stream_video_file(&video_path, None, false).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(resp.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        resp.headers()[header::CONTENT_LENGTH],
        payload.len().to_string()
    );
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(&body[..], payload);

    // 206 Partial Content
    let resp = stream_video_file(&video_path, Some("bytes=10-19"), false).await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()[header::CONTENT_RANGE],
        format!("bytes 10-19/{}", payload.len())
    );
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "10");
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert_eq!(&body[..], b"abcdefghij");

    // HEAD returns empty body with headers intact
    let resp = stream_video_file(&video_path, Some("bytes=0-9"), true).await;
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "10");
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    assert!(body.is_empty());

    // 416 Range Not Satisfiable
    let resp = stream_video_file(&video_path, Some("bytes=999-"), false).await;
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        resp.headers()[header::CONTENT_RANGE],
        format!("bytes */{}", payload.len())
    );
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "0");

    // 404 Not Found
    let missing = tmp.path().join("nope.mp4");
    let resp = stream_video_file(&missing, None, false).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
