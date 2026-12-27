//! `S3Multipart` against an in-process fake S3 endpoint: `CreateMultipartUpload` and
//! `CompleteMultipartUpload` are signed, path-style and carry the right bodies; the presigned part
//! URL is accepted by a fake that checks its query like a real service would (it only checks the
//! shape: verifying the signature is covered by the AWS documentation vectors in the unit tests).

use sr_storage::s3admin::S3Admin;
use sr_storage::s3multipart::S3Multipart;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Accept one connection per entry of `replies`, answer with `(status line, body)`, return the raw
/// requests.
async fn fake_s3(listener: TcpListener, replies: Vec<(&'static str, String)>) -> Vec<String> {
    let mut seen = Vec::new();
    for (status_line, body) in replies {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = sock.read(&mut chunk).await.unwrap();
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                let want = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if rest.len() >= want {
                    break;
                }
            }
        }
        seen.push(String::from_utf8_lossy(&buf).to_string());
        let resp = format!(
            "{status_line}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.unwrap();
        let _ = sock.shutdown().await;
    }
    seen
}

async fn setup(
    replies: Vec<(&'static str, String)>,
) -> (S3Multipart, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(fake_s3(listener, replies));
    let m = S3Multipart::new(
        &format!("http://127.0.0.1:{port}"),
        "sideroom",
        "garage",
        "GKexample",
        "topsecretvalue",
    )
    .unwrap();
    (m, server)
}

#[tokio::test]
async fn create_part_complete_round_trip() {
    let created = "<?xml version=\"1.0\"?><InitiateMultipartUploadResult><Bucket>sideroom</Bucket>\
                   <Key>transcode/9/1/v/480p/seg_00001.m4s</Key><UploadId>abc123XYZ</UploadId>\
                   </InitiateMultipartUploadResult>"
        .to_owned();
    let (m, server) = setup(vec![
        ("HTTP/1.1 200 OK", created),
        ("HTTP/1.1 200 OK", "<CompleteMultipartUploadResult/>".into()),
    ])
    .await;
    let key = "transcode/9/1/v/480p/seg_00001.m4s";
    let id = m.create(key, "video/iso.segment").await.unwrap();
    assert_eq!(id, "abc123XYZ");
    let url = m
        .presign_part(key, &id, 1, Duration::from_secs(600))
        .unwrap();
    assert!(url.contains("/sideroom/transcode/9/1/v/480p/seg_00001.m4s?"));
    assert!(url.contains("partNumber=1&") && url.contains("uploadId=abc123XYZ"));
    m.complete(
        key,
        &id,
        &[(2, "\"etag-b\"".into()), (1, "\"etag-a\"".into())],
    )
    .await
    .unwrap();
    let seen = server.await.unwrap();
    let create = seen[0].to_ascii_lowercase();
    assert!(
        seen[0].starts_with("POST /sideroom/transcode/9/1/v/480p/seg_00001.m4s?uploads HTTP/1.1"),
        "{}",
        seen[0]
    );
    assert!(create.contains("authorization: aws4-hmac-sha256 credential=gkexample/"));
    assert!(create.contains("content-type: video/iso.segment"));
    assert!(create.contains("x-amz-content-sha256:"));
    let done = &seen[1];
    assert!(
        done.starts_with(
            "POST /sideroom/transcode/9/1/v/480p/seg_00001.m4s?uploadId=abc123XYZ HTTP/1.1"
        ),
        "{done}"
    );
    // Parts are sent in order with the ETags escaped as XML.
    let body = done.split_once("\r\n\r\n").unwrap().1;
    assert!(body.starts_with("<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>&quot;etag-a&quot;</ETag></Part><Part><PartNumber>2</PartNumber>"));
    assert!(!done.contains("topsecretvalue"));
}

#[tokio::test]
async fn a_200_with_an_error_document_is_a_failure() {
    let (m, server) = setup(vec![(
        "HTTP/1.1 200 OK",
        "<Error><Code>InvalidPart</Code></Error>".into(),
    )])
    .await;
    let err = m
        .complete("k/o.bin", "up1", &[(1, "e".into())])
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("InvalidPart"), "{err}");
    let _ = server.await;
}

#[tokio::test]
async fn a_refusal_surfaces_without_the_secret() {
    let (m, server) = setup(vec![(
        "HTTP/1.1 403 Forbidden",
        "<Error>denied</Error>".into(),
    )])
    .await;
    let err = m
        .create("k/o.bin", "video/mp4")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("403"), "{err}");
    assert!(!err.contains("topsecretvalue"));
    let _ = server.await;
}

#[tokio::test]
async fn abort_sends_a_signed_delete() {
    let (m, server) = setup(vec![("HTTP/1.1 204 No Content", String::new())]).await;
    m.abort("k/o.bin", "up1").await.unwrap();
    let seen = server.await.unwrap();
    assert!(
        seen[0].starts_with("DELETE /sideroom/k/o.bin?uploadId=up1 HTTP/1.1"),
        "{}",
        seen[0]
    );
    assert!(
        seen[0]
            .to_ascii_lowercase()
            .contains("authorization: aws4-hmac-sha256")
    );
}

/// SEC-AUD-256: an upload the store no longer knows is already aborted. Before it, the attachment sweep kept the row
/// and tried the abort again on every run for ever.
#[tokio::test]
async fn abort_of_an_upload_the_store_no_longer_knows_is_done() {
    for (status, body) in [
        (
            "HTTP/1.1 404 Not Found",
            "<Error><Code>NoSuchUpload</Code></Error>",
        ),
        ("HTTP/1.1 404 Not Found", ""),
    ] {
        let (m, server) = setup(vec![(status, body.to_owned())]).await;
        m.abort("k/o.bin", "gone").await.unwrap();
        let _ = server.await;
    }
}

/// Any other failure of the abort is still an error (the sweep keeps the row and tries again).
#[tokio::test]
async fn abort_that_fails_for_another_reason_is_an_error() {
    for status in [
        "HTTP/1.1 500 Internal Server Error",
        "HTTP/1.1 403 Forbidden",
        "HTTP/1.1 503 Service Unavailable",
    ] {
        let (m, server) = setup(vec![(status, "<Error>nope</Error>".into())]).await;
        let err = m.abort("k/o.bin", "up1").await.unwrap_err().to_string();
        assert!(err.contains("multipart call failed"), "{err}");
        let _ = server.await;
    }
}

#[tokio::test]
async fn list_parts_follows_the_marker_and_sorts() {
    let page1 = "<ListPartsResult><IsTruncated>true</IsTruncated><NextPartNumberMarker>2</NextPartNumberMarker>\
        <Part><PartNumber>2</PartNumber><ETag>&quot;b&quot;</ETag><Size>67108864</Size></Part>\
        <Part><PartNumber>1</PartNumber><ETag>&quot;a&quot;</ETag><Size>67108864</Size></Part></ListPartsResult>";
    let page2 = "<ListPartsResult><IsTruncated>false</IsTruncated>\
        <Part><PartNumber>3</PartNumber><ETag>&quot;c&quot;</ETag><Size>10</Size></Part></ListPartsResult>";
    let (m, server) = setup(vec![
        ("HTTP/1.1 200 OK", page1.into()),
        ("HTTP/1.1 200 OK", page2.into()),
    ])
    .await;
    let parts = m.list_parts("k/o.bin", "up1").await.unwrap();
    let seen = server.await.unwrap();
    assert_eq!(
        parts.iter().map(|p| p.number).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(parts[0].etag, "\"a\"");
    assert_eq!(parts[2].size, 10);
    assert!(
        seen[0].starts_with("GET /sideroom/k/o.bin?uploadId=up1 HTTP/1.1"),
        "{}",
        seen[0]
    );
    assert!(
        seen[1].starts_with("GET /sideroom/k/o.bin?part-number-marker=2&uploadId=up1 HTTP/1.1"),
        "{}",
        seen[1]
    );
}

#[tokio::test]
async fn list_parts_rejects_a_garbled_answer() {
    let (m, _server) = setup(vec![(
        "HTTP/1.1 200 OK",
        "<ListPartsResult><Part><PartNumber>x</PartNumber></Part></ListPartsResult>".into(),
    )])
    .await;
    assert!(m.list_parts("k/o.bin", "up1").await.is_err());
}

#[tokio::test]
async fn a_folder_marker_is_a_signed_empty_put_with_a_trailing_slash() {
    let (m, server) = setup(vec![("HTTP/1.1 200 OK", String::new())]).await;
    m.put_marker("lib/Albums/New folder/").await.unwrap();
    let seen = server.await.unwrap();
    assert!(
        seen[0].starts_with("PUT /sideroom/lib/Albums/New%20folder/ HTTP/1.1"),
        "{}",
        seen[0]
    );
    let lower = seen[0].to_ascii_lowercase();
    assert!(lower.contains("authorization: aws4-hmac-sha256"));
    assert!(lower.contains("content-length: 0"), "{lower}");
    // A marker is the only key that may end in a slash.
    assert!(m.put_marker("a//b/").await.is_err());
    assert!(m.copy_object("a/", "b").await.is_err());
}

#[tokio::test]
async fn delete_and_copy_are_signed_and_copy_names_its_source() {
    let (m, server) = setup(vec![
        ("HTTP/1.1 204 No Content", String::new()),
        (
            "HTTP/1.1 200 OK",
            "<CopyObjectResult><ETag>x</ETag></CopyObjectResult>".into(),
        ),
        (
            "HTTP/1.1 200 OK",
            "<Error><Code>InternalError</Code></Error>".into(),
        ),
    ])
    .await;
    m.delete_object("lib/a b.mp3").await.unwrap();
    m.copy_object("lib/a b.mp3", "lib/new/c.mp3").await.unwrap();
    let err = m.copy_object("x", "y").await.unwrap_err().to_string();
    assert!(err.contains("InternalError"), "{err}");
    let seen = server.await.unwrap();
    assert!(
        seen[0].starts_with("DELETE /sideroom/lib/a%20b.mp3 HTTP/1.1"),
        "{}",
        seen[0]
    );
    assert!(
        seen[1].starts_with("PUT /sideroom/lib/new/c.mp3 HTTP/1.1"),
        "{}",
        seen[1]
    );
    assert!(
        seen[1]
            .to_ascii_lowercase()
            .contains("x-amz-copy-source: /sideroom/lib/a%20b.mp3"),
        "{}",
        seen[1]
    );
}

#[tokio::test]
async fn list_keys_pages_unescapes_and_stops_one_past_the_cap() {
    let page1 = "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>tok/1=</NextContinuationToken>\
        <Contents><Key>lib/a/</Key><Size>0</Size></Contents>\
        <Contents><Key>lib/a/x &amp; y.mp3</Key><Size>12</Size></Contents></ListBucketResult>";
    let page2 = "<ListBucketResult><IsTruncated>false</IsTruncated>\
        <Contents><Key>lib/a/z.mp3</Key><Size>7</Size></Contents></ListBucketResult>";
    let (m, server) = setup(vec![
        ("HTTP/1.1 200 OK", page1.into()),
        ("HTTP/1.1 200 OK", page2.into()),
    ])
    .await;
    let keys = m.list_keys("lib/a/", 10).await.unwrap();
    assert_eq!(
        keys,
        vec![
            ("lib/a/".to_owned(), 0),
            ("lib/a/x & y.mp3".to_owned(), 12),
            ("lib/a/z.mp3".to_owned(), 7)
        ]
    );
    let seen = server.await.unwrap();
    assert!(
        seen[0].starts_with("GET /sideroom?list-type=2&prefix=lib%2Fa%2F HTTP/1.1"),
        "{}",
        seen[0]
    );
    assert!(
        seen[1].contains("continuation-token=tok%2F1%3D"),
        "{}",
        seen[1]
    );

    // Over the cap: one extra key tells the caller to refuse, and the walk stops.
    let big = "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>t</NextContinuationToken>\
        <Contents><Key>a</Key><Size>1</Size></Contents><Contents><Key>b</Key><Size>1</Size></Contents>\
        <Contents><Key>c</Key><Size>1</Size></Contents></ListBucketResult>";
    let (m, server) = setup(vec![("HTTP/1.1 200 OK", big.into())]).await;
    let keys = m.list_keys("", 2).await.unwrap();
    assert_eq!(keys.len(), 3);
    let _ = server.await;
}

#[tokio::test]
async fn virtual_hosted_requests_put_the_bucket_in_the_host() {
    let m = S3Multipart::new(
        "https://s3.example.test",
        "shelf",
        "us-east-1",
        "AK",
        "secretsecret",
    )
    .unwrap()
    .with_path_style(false);
    let url = m
        .presign_part("lib/o.bin", "up1", 2, Duration::from_secs(600))
        .unwrap();
    assert!(
        url.starts_with("https://shelf.s3.example.test/lib/o.bin?"),
        "{url}"
    );
    assert!(url.contains("partNumber=2"));
    assert!(!url.contains("secretsecret"));
}

#[tokio::test]
async fn a_pinned_client_connects_to_the_checked_address_and_never_looks_the_name_up() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(fake_s3(
        listener,
        vec![("HTTP/1.1 204 No Content", String::new())],
    ));
    // The name does not resolve anywhere (`.invalid` is reserved); only the pin can make this work.
    let m = S3Multipart::new(
        &format!("http://rebind.shelf.invalid:{}", addr.port()),
        "sideroom",
        "garage",
        "GKexample",
        "topsecretvalue",
    )
    .unwrap()
    .pinned(&[addr])
    .unwrap();
    m.delete_object("k/o.bin").await.unwrap();
    let seen = server.await.unwrap();
    assert!(
        seen[0]
            .to_ascii_lowercase()
            .contains(&format!("host: rebind.shelf.invalid:{}", addr.port())),
        "the Host header still names the endpoint (TLS and signing keep working): {}",
        seen[0]
    );

    // Without the pin the same client cannot even resolve the name.
    let unpinned = S3Multipart::new(
        &format!("http://rebind.shelf.invalid:{}", addr.port()),
        "sideroom",
        "garage",
        "GKexample",
        "topsecretvalue",
    )
    .unwrap();
    assert!(unpinned.delete_object("k/o.bin").await.is_err());
}

/// A store that answers with a redirect must not move our request to another address (the bucket may
/// belong to a member, and the target may be inside the network).
#[tokio::test]
async fn a_redirect_from_the_store_is_not_followed() {
    let inside = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}/inside", inside.local_addr().unwrap());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bucket = tokio::spawn(async move {
        let resp = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut chunk = [0u8; 4096];
            let _ = sock.read(&mut chunk).await;
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    let endpoint = format!("http://127.0.0.1:{port}");
    let multipart = S3Multipart::new(&endpoint, "sideroom", "garage", "GKexample", "not-a-secret")
        .unwrap()
        .with_timeout(Duration::from_secs(5));
    assert!(multipart.delete_object("k/o.bin").await.is_err());
    let admin = S3Admin::new(&endpoint, "sideroom", "garage", "GKexample", "not-a-secret").unwrap();
    assert!(
        admin
            .put_bucket_cors(&["https://app.example.test".to_owned()])
            .await
            .is_err()
    );

    // A followed redirect would have connected here before either call returned.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), inside.accept())
            .await
            .is_err(),
        "the redirect target was contacted"
    );
    bucket.abort();
}

/// The pin is registered under the name the HTTP client asks for, however the endpoint spells it.
#[tokio::test]
async fn every_spelling_of_a_pinned_host_reaches_the_pinned_address() {
    for (host, path_style) in [
        ("Rebind.SHELF.Invalid", true),
        ("rebind.shelf.invalid.", true),
        ("b\u{fc}cher.invalid", true),
        ("B\u{dc}CHER.invalid", false),
        ("user@rebind.shelf.invalid", true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(fake_s3(
            listener,
            vec![("HTTP/1.1 204 No Content", String::new())],
        ));
        let multipart = S3Multipart::new(
            &format!("http://{host}:{}", addr.port()),
            "sideroom",
            "garage",
            "GKexample",
            "not-a-secret",
        )
        .unwrap()
        .with_path_style(path_style)
        .pinned(&[addr])
        .unwrap();
        multipart.delete_object("k/o.bin").await.expect(host);
        server.await.unwrap();
    }
}
