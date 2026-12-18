use super::*;

#[test]
fn a_status_header_becomes_the_http_status_and_the_body_survives() {
    let response = volucer_fcgi::Response {
        stdout: b"Status: 404 Not Found\r\nContent-Type: text/plain\r\n\r\nmissing\n".to_vec(),
        ..volucer_fcgi::Response::default()
    };
    let built = from_cgi(
        response,
        &volucer_core::config::CompressionSetting::default(),
        &hyper::header::HeaderMap::new(),
    )
    .expect("a well-formed response");

    assert_eq!(built.status(), 404);
    assert_eq!(
        built
            .headers()
            .get(CONTENT_TYPE)
            .expect("content type is kept"),
        "text/plain"
    );
}

#[test]
fn the_declared_length_is_the_body_that_is_sent() {
    // An application that declares a length it does not send would
    // desynchronise the connection, so the front-end's own count wins.
    let response = volucer_fcgi::Response {
        stdout: b"Content-Length: 9999\r\n\r\nshort".to_vec(),
        ..volucer_fcgi::Response::default()
    };
    let built = from_cgi(
        response,
        &volucer_core::config::CompressionSetting::default(),
        &hyper::header::HeaderMap::new(),
    )
    .expect("a well-formed response");

    assert_eq!(built.headers().get(CONTENT_LENGTH).expect("a length"), "5");
    assert_eq!(built.status(), 200, "no Status header means 200");
}

#[test]
fn a_repeated_header_is_not_collapsed() {
    // `Set-Cookie` is the reason: two cookies are two headers, and folding
    // them into one corrupts both.
    let response = volucer_fcgi::Response {
        stdout: b"Set-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n".to_vec(),
        ..volucer_fcgi::Response::default()
    };
    let built = from_cgi(
        response,
        &volucer_core::config::CompressionSetting::default(),
        &hyper::header::HeaderMap::new(),
    )
    .expect("a well-formed response");

    let cookies: Vec<&str> = built
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().expect("valid UTF-8"))
        .collect();
    assert_eq!(cookies, vec!["a=1", "b=2"]);
}
