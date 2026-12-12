//! The CLI's [`ServiceClient`]: `SERVICE <endpoint> { … }` blocks are executed
//! over HTTP with the SPARQL Protocol (POST form, JSON results). rete-core owns
//! the parsing; this is only transport.

use rete_core::{parse_sparql_json_results, Binding, ServiceClient};

/// Cap on a SERVICE response body — a runaway endpoint must not exhaust RAM.
const MAX_RESPONSE: u64 = 256 * 1024 * 1024;

pub(crate) struct HttpServiceClient;

impl ServiceClient for HttpServiceClient {
    fn query(&self, endpoint: &str, query: &str) -> Result<Vec<Binding>, String> {
        let agent = rete_core::http::agent_builder()
            .timeout(std::time::Duration::from_secs(120))
            .build();
        let resp = agent
            .post(endpoint)
            .set("Accept", "application/sparql-results+json")
            // Public endpoints (Wikidata in particular) require an identifying
            // User-Agent and may throttle or reject the library default.
            .set("User-Agent", "rete-cli (SPARQL SERVICE federation)")
            .send_form(&[("query", query)])
            // ureq's error text already names the URL: no prefix here.
            .map_err(|e| e.to_string())?;
        // ureq 2 does not send a POST again on 307/308 and returns the 3xx
        // response as `Ok`; any status that is not 2xx is an error here.
        let status = resp.status();
        if !(200..300).contains(&status) {
            return Err(match resp.header("Location") {
                Some(location) => format!(
                    "{endpoint}: HTTP {status} (redirect to {location}; a POST is not sent again)"
                ),
                None => format!("{endpoint}: HTTP {status}"),
            });
        }
        let mut body = String::new();
        use std::io::Read;
        resp.into_reader()
            .take(MAX_RESPONSE)
            .read_to_string(&mut body)
            .map_err(|e| format!("{endpoint}: reading results: {e}"))?;
        parse_sparql_json_results(&body).map_err(|e| format!("{endpoint}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    fn endpoint(status: &'static str, body: &'static str) -> String {
        endpoint_with_headers(status, "", body)
    }

    /// Serves one canned response. `headers` is inserted as is; each header
    /// ends with `\r\n`.
    fn endpoint_with_headers(
        status: &'static str,
        headers: &'static str,
        body: &'static str,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sparql", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/sparql-results+json\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    #[test]
    fn service_client_posts_and_parses_sparql_json() {
        let body = r#"{"head":{"vars":["x"]},"results":{"bindings":[{"x":{"type":"uri","value":"http://example.test/x"}}]}}"#;
        let rows = HttpServiceClient
            .query(&endpoint("200 OK", body), "SELECT ?x WHERE { ?x ?p ?o }")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["x"], "<http://example.test/x>");
    }

    #[test]
    fn service_client_surfaces_http_and_result_errors() {
        let http = HttpServiceClient
            .query(
                &endpoint("500 Internal Server Error", ""),
                "SELECT * WHERE { ?s ?p ?o }",
            )
            .unwrap_err();
        assert!(http.contains("500"));

        let parse = HttpServiceClient
            .query(
                &endpoint("200 OK", "not json"),
                "SELECT * WHERE { ?s ?p ?o }",
            )
            .unwrap_err();
        assert!(!parse.is_empty());
    }

    #[test]
    fn service_client_reports_redirect_with_endpoint_status_and_location() {
        let url = endpoint_with_headers(
            "308 Permanent Redirect",
            "Location: https://example.test/sparql\r\n",
            "",
        );
        let err = HttpServiceClient
            .query(&url, "SELECT * WHERE { ?s ?p ?o }")
            .unwrap_err();
        assert!(err.contains(&url), "{err}");
        assert!(err.contains("308"), "{err}");
        assert!(err.contains("https://example.test/sparql"), "{err}");
    }

    #[test]
    fn service_client_parse_error_names_the_endpoint() {
        let url = endpoint("200 OK", "not json");
        let err = HttpServiceClient
            .query(&url, "SELECT * WHERE { ?s ?p ?o }")
            .unwrap_err();
        assert!(err.starts_with(&format!("{url}: ")), "{err}");
    }
}
