use uwebsockets_rs::http_request::HttpRequest as SyncHttpRequest;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpRequest {
    pub headers: Vec<(String, String)>,
    pub full_url: String,
    pub url: String,
    pub method: String,
    pub case_sensitive_method: String,
    pub parameters: Vec<String>,
}

impl HttpRequest {
    pub fn get_header(&self, header_name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(header_name))
            .map(|(_, value)| value.as_str())
    }

    /// Returns `true` when the request carries a body — either via
    /// `Transfer-Encoding` (e.g. `chunked`) or a non-zero `Content-Length`.
    ///
    /// Bodyless `GET`/`HEAD` requests return `false` so no `on_data` callback
    /// or body channel is allocated for them.
    pub(crate) fn expects_body(&self) -> bool {
        if self.get_header("transfer-encoding").is_some() {
            return true;
        }
        if let Some(len_str) = self.get_header("content-length") {
            if let Ok(len) = len_str.trim().parse::<usize>() {
                return len > 0;
            }
        }
        false
    }
}

impl From<&SyncHttpRequest> for HttpRequest {
    fn from(request: &SyncHttpRequest) -> Self {
        let mut headers = Vec::new();
        request.for_each_header_bytes(|key, value| {
            headers.push((
                String::from_utf8_lossy(key).into_owned(),
                String::from_utf8_lossy(value).into_owned(),
            ));
        });

        let mut parameters = Vec::new();
        let mut param_index: u16 = 0;
        while let Some(param) = request.get_parameter_bytes(param_index) {
            parameters.push(String::from_utf8_lossy(param).into_owned());
            match param_index.checked_add(1) {
                Some(next) => param_index = next,
                None => break,
            }
        }

        HttpRequest {
            headers,
            full_url: String::from_utf8_lossy(request.get_full_url_bytes()).into_owned(),
            url: String::from_utf8_lossy(request.get_url_bytes()).into_owned(),
            method: String::from_utf8_lossy(request.get_method_bytes()).into_owned(),
            case_sensitive_method: String::from_utf8_lossy(
                request.get_case_sensitive_method_bytes(),
            )
            .into_owned(),
            parameters,
        }
    }
}

impl From<&mut SyncHttpRequest> for HttpRequest {
    fn from(request: &mut SyncHttpRequest) -> Self {
        Self::from(&*request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_with_headers(method: &str, headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            full_url: "/test".to_string(),
            url: "/test".to_string(),
            method: method.to_string(),
            case_sensitive_method: method.to_uppercase(),
            parameters: Vec::new(),
        }
    }

    #[test]
    fn expects_body_is_false_for_get_without_body_headers() {
        let req = request_with_headers("get", &[("host", "localhost")]);
        assert!(!req.expects_body());
    }

    #[test]
    fn expects_body_is_false_for_zero_content_length() {
        let req = request_with_headers("post", &[("content-length", "0")]);
        assert!(!req.expects_body());
    }

    #[test]
    fn expects_body_is_false_for_invalid_content_length() {
        let req = request_with_headers("post", &[("content-length", "not-a-number")]);
        assert!(!req.expects_body());
    }

    #[test]
    fn expects_body_is_true_for_nonzero_content_length() {
        let req = request_with_headers("post", &[("content-length", "42")]);
        assert!(req.expects_body());

        let req_cased = request_with_headers("post", &[("Content-Length", " 128 ")]);
        assert!(req_cased.expects_body());
    }

    #[test]
    fn expects_body_is_true_for_transfer_encoding_chunked() {
        let req = request_with_headers("post", &[("transfer-encoding", "chunked")]);
        assert!(req.expects_body());

        let req_cased = request_with_headers("post", &[("Transfer-Encoding", "gzip, chunked")]);
        assert!(req_cased.expects_body());
    }

    #[test]
    fn get_header_matches_case_insensitively() {
        let req = request_with_headers("get", &[("content-type", "application/json")]);
        assert_eq!(req.get_header("content-type"), Some("application/json"));
        assert_eq!(req.get_header("Content-Type"), Some("application/json"));
        assert_eq!(req.get_header("x-missing"), None);
    }
}
