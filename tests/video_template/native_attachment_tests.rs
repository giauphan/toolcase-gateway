//! Unit and integration tests for Hatch CVM native attachment items and workspace conditioning.

use toolcase_gateway::museai::chat::{
    build_muse_chat_request_with_items, extract_attachment_items,
};
use toolcase_gateway::museai::video::parse_and_validate_video_request;

#[test]
fn test_chat_request_payload_without_items_uses_canonical_message_field() {
    let payload =
        build_muse_chat_request_with_items("Hello from test", Some("test-session-123"), None);
    assert_eq!(payload["message"], "Hello from test");
    assert_eq!(payload["session_id"], "test-session-123");
    assert!(payload.get("items").is_none());
    assert!(payload["capabilities"].as_array().is_some());
}

#[test]
fn test_chat_request_payload_with_empty_items_uses_canonical_message_field() {
    let empty: Vec<serde_json::Value> = Vec::new();
    let payload = build_muse_chat_request_with_items(
        "Generate a sunset video",
        Some("test-session-456"),
        Some(&empty),
    );
    assert_eq!(payload["message"], "Generate a sunset video");
    assert_eq!(payload["session_id"], "test-session-456");
    assert!(payload.get("items").is_none());
}

#[test]
fn test_chat_request_payload_with_file_ref_items_matches_hatch_wire_schema() {
    let items = vec![serde_json::json!({
        "type": "file_ref",
        "mime_type": "image/png",
        "filename": "owl.png",
        "path": "workspace/your_files/owl.png"
    })];

    let payload = build_muse_chat_request_with_items(
        "Animate this owl in the moonlight",
        Some("session-789"),
        Some(&items),
    );

    // When items are present, Hatch CVM requires the top-level "items" array, not "message"
    assert!(payload.get("message").is_none());
    assert_eq!(payload["session_id"], "session-789");

    let items_arr = payload["items"]
        .as_array()
        .expect("items array must be present");
    assert_eq!(items_arr.len(), 2);

    // Item 0 is the file_ref attachment
    assert_eq!(items_arr[0]["type"], "file_ref");
    assert_eq!(items_arr[0]["mime_type"], "image/png");
    assert_eq!(items_arr[0]["filename"], "owl.png");
    assert_eq!(items_arr[0]["path"], "workspace/your_files/owl.png");

    // Item 1 is the text prompt
    assert_eq!(items_arr[1]["type"], "text");
    assert_eq!(items_arr[1]["text"], "Animate this owl in the moonlight");
}

#[test]
fn test_video_request_generates_attachment_items_metadata() {
    let payload = serde_json::json!({
        "prompt": "Animate owl flapping wings",
        "image": "/muse-ai/v1/images/img-owl-1234/content"
    });

    let req = parse_and_validate_video_request(&serde_json::to_vec(&payload).unwrap())
        .expect("video request parsing must succeed");

    let items = extract_attachment_items(&req.request_json)
        .expect("attachment_items must be extracted from request_json");
    assert_eq!(items.len(), 1);

    let first = &items[0];
    assert_eq!(first["type"], "file_ref");
    assert_eq!(first["mime_type"], "image/png");
    assert_eq!(first["filename"], "img-owl-1234.png");
    assert_eq!(first["path"], "workspace/your_files/img-owl-1234.png");
    assert_eq!(first["internal_job_id"], "img-owl-1234");
    assert_eq!(
        first["internal_ref"],
        "/muse-ai/v1/images/img-owl-1234/content"
    );
}

#[test]
fn test_multipart_video_request_populates_attachment_items() {
    let boundary = "---------------------------9876543210";
    let fake_png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4";

    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"prompt\"\r\n\r\n");
    body.extend_from_slice(b"Animate the moonlight owl glowing\r\n");

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"image\"; filename=\"Moonlit Owl.png\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: image/png\r\n\r\n");
    body.extend_from_slice(fake_png);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let req = parse_and_validate_video_request(&body)
        .expect("multipart video request parsing must succeed");

    let items = extract_attachment_items(&req.request_json)
        .expect("attachment_items must be extracted from multipart request_json");
    assert_eq!(items.len(), 1);

    let first = &items[0];
    assert_eq!(first["type"], "file_ref");
    assert_eq!(first["mime_type"], "image/png");
    let fname = first["filename"].as_str().unwrap();
    assert!(fname.starts_with("img-upload-"));
    assert!(fname.ends_with(".png"));

    let vpath = first["path"].as_str().unwrap();
    assert!(vpath.starts_with("workspace/your_files/img-upload-"));
    assert!(vpath.ends_with(".png"));
}

#[test]
fn test_video_data_uri_upload_preserves_decodable_base64_for_cvm_upload() {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;

    let raw_png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";
    let data_uri = format!("data:image/png;base64,{}", BASE64.encode(raw_png));
    let payload = serde_json::json!({
        "prompt": "Animate uploaded image",
        "images": [data_uri]
    });

    let req = parse_and_validate_video_request(&serde_json::to_vec(&payload).unwrap())
        .expect("video request with data URI must succeed");

    // Compact summary preserved for persistence/logs
    assert!(req
        .attachment_url
        .as_deref()
        .unwrap_or("")
        .contains("bytes>"));

    // Attachment item stages decoded bytes to local media storage (zero-copy request_json)
    // or falls back to data_uri if staging fails.
    let items =
        extract_attachment_items(&req.request_json).expect("attachment_items must be present");
    assert_eq!(items.len(), 1);
    let decoded = if let Some(staged_id) = items[0]["internal_job_id"].as_str() {
        assert!(staged_id.starts_with("img-datauri-"));
        assert!(items[0].get("data_uri").is_none());
        let (bytes, _) = toolcase_gateway::museai::image::load_image_media(staged_id)
            .expect("staged DataUri media must be readable via load_image_media");
        bytes
    } else {
        let wire_uri = items[0]["data_uri"]
            .as_str()
            .expect("data_uri fallback must be string");
        let (_, b64) = wire_uri.split_once(";base64,").expect("base64 prefix");
        BASE64
            .decode(b64)
            .expect("attachment data_uri must decode to original bytes")
    };
    assert_eq!(decoded, raw_png);
}

#[test]
fn test_image_request_supports_data_uri_and_multipart_attachments() {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use toolcase_gateway::museai::parse_and_validate_image_request;

    let raw_png: &[u8] =
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15c4";
    let data_uri = format!("data:image/png;base64,{}", BASE64.encode(raw_png));
    let json_payload = serde_json::json!({
        "prompt": "Restyle this uploaded portrait as watercolor",
        "images": [data_uri]
    });
    let req = parse_and_validate_image_request(&serde_json::to_vec(&json_payload).unwrap())
        .expect("image request with data URI must succeed");
    let items = extract_attachment_items(&req.request_json)
        .expect("image request must populate attachment_items");
    assert_eq!(items.len(), 1);
    let decoded = if let Some(staged_id) = items[0]["internal_job_id"].as_str() {
        assert!(staged_id.starts_with("img-datauri-"));
        let (bytes, _) = toolcase_gateway::museai::image::load_image_media(staged_id)
            .expect("staged DataUri image must be readable");
        bytes
    } else {
        let wire_uri = items[0]["data_uri"].as_str().unwrap();
        let (_, b64) = wire_uri.split_once(";base64,").unwrap();
        BASE64.decode(b64).unwrap()
    };
    assert_eq!(decoded, raw_png);

    // Also verify multipart/form-data upload on create-image
    let boundary = "---------------------------imageupload123";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"prompt\"\r\n\r\n");
    body.extend_from_slice(b"Enhance this uploaded photo\r\n");
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"image\"; filename=\"photo.png\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: image/png\r\n\r\n");
    body.extend_from_slice(raw_png);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let mp_req =
        parse_and_validate_image_request(&body).expect("multipart image request must succeed");
    let mp_items = extract_attachment_items(&mp_req.request_json)
        .expect("multipart image request must populate attachment_items");
    assert_eq!(mp_items.len(), 1);
    assert_eq!(mp_items[0]["type"], "file_ref");
}

#[test]
fn test_chat_completions_extracts_multimodal_image_url_attachments() {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;

    let raw_png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    let data_uri = format!("data:image/png;base64,{}", BASE64.encode(raw_png));
    let chat_req = serde_json::json!({
        "model": "muse",
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "Describe this image"},
                    {"type": "image_url", "image_url": {"url": data_uri}}
                ]
            }
        ]
    });

    let items = extract_attachment_items(&serde_json::to_vec(&chat_req).unwrap())
        .expect("multimodal chat request must extract attachment_items");
    assert_eq!(items.len(), 1);
    let decoded = if let Some(staged_id) = items[0]["internal_job_id"].as_str() {
        assert!(staged_id.starts_with("img-datauri-"));
        let (bytes, _) = toolcase_gateway::museai::image::load_image_media(staged_id)
            .expect("staged multimodal chat DataUri must be readable");
        bytes
    } else {
        let wire_uri = items[0]["data_uri"].as_str().unwrap();
        let (_, b64) = wire_uri.split_once(";base64,").unwrap();
        BASE64.decode(b64).unwrap()
    };
    assert_eq!(decoded, raw_png);
}
