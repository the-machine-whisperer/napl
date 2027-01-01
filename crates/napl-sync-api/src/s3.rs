use crate::transport::Transport;
use crate::wire::{is_hash, unavailable, SyncError};
use rusty_s3::actions::{DeleteObject, GetObject, PutObject, S3Action};
use rusty_s3::{Bucket, Credentials, UrlStyle};
use std::time::{Duration, Instant};

const SIGN_SECONDS: u64 = 60;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const REGION: &str = "us-east-1";

#[derive(Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    Created,
    Exists,
}

/// An object as the bucket lists it: `written` is the bucket's own time stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub written: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub objects: Vec<Listed>,
    /// The key the next page starts after, when there is one.
    pub next: Option<String>,
}

#[derive(Clone)]
pub struct ObjectStore {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

pub fn object_key(project: &str, name: &str) -> String {
    format!("objects/{project}/{name}")
}

fn between<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{tag}>"))?;
    rest.split_once(&format!("</{tag}>"))
        .map(|(inside, _)| inside)
}

fn page(prefix: &str, listing: &str) -> Result<Page, SyncError> {
    let mut objects = Vec::new();
    let mut last = None;
    for entry in listing.split("<Contents>").skip(1) {
        let (Some(key), Some(written)) = (between(entry, "Key"), between(entry, "LastModified"))
        else {
            return Err(outage("the listing has an entry with no key or time"));
        };
        last = Some(key);
        if let Some(name) = key.strip_prefix(prefix).filter(|name| is_hash(name)) {
            objects.push(Listed {
                name: name.to_string(),
                written: written.to_string(),
            });
        }
    }
    let next = match between(listing, "IsTruncated") {
        Some("false") => None,
        Some("true") => Some(
            last.ok_or_else(|| outage("the listing is cut short and empty"))?
                .to_string(),
        ),
        _ => return Err(outage("the listing does not say whether it is complete")),
    };
    Ok(Page { objects, next })
}

fn outage(error: impl std::fmt::Display) -> SyncError {
    unavailable(format!("object storage: {error}"))
}

/// A request that got no answer, or not all of one. The signed address is left
/// out: whoever reads the error could use it until it expires.
fn lost(error: reqwest::Error) -> SyncError {
    outage(error.without_url())
}

/// Sends a request, and once more when no answer came, both within the time of
/// one request. A response is an answer, whatever then becomes of its body.
async fn answered(request: reqwest::RequestBuilder) -> Result<reqwest::Response, SyncError> {
    let started = Instant::now();
    let again = request.try_clone();
    let failed = match request.send().await {
        Ok(response) => return Ok(response),
        Err(error) => error,
    };
    let left = REQUEST_TIMEOUT.saturating_sub(started.elapsed());
    match again.filter(|_| !left.is_zero()) {
        Some(again) => again.timeout(left).send().await.map_err(lost),
        None => Err(lost(failed)),
    }
}

impl ObjectStore {
    pub fn new(config: &S3Config, transport: &Transport) -> Result<ObjectStore, String> {
        transport.secure_endpoint(&config.endpoint)?;
        let endpoint = config
            .endpoint
            .parse()
            .map_err(|error| format!("S3 endpoint {}: {error}", config.endpoint))?;
        let bucket = Bucket::new(endpoint, UrlStyle::Path, config.bucket.clone(), REGION)
            .map_err(|error| format!("S3 bucket: {error}"))?;
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .use_preconfigured_tls(transport.client_config())
            .build()
            .map_err(|error| format!("http client: {error}"))?;
        Ok(ObjectStore {
            bucket,
            credentials: Credentials::new(config.access_key.clone(), config.secret_key.clone()),
            http,
        })
    }

    pub async fn put_if_absent(
        &self,
        project: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> Result<Stored, SyncError> {
        let key = object_key(project, name);
        let mut action = PutObject::new(&self.bucket, Some(&self.credentials), &key);
        action.headers_mut().insert("if-none-match", "*");
        let url = action.sign(Duration::from_secs(SIGN_SECONDS));
        let request = self.http.put(url).header("if-none-match", "*").body(bytes);
        let response = answered(request).await?;
        match response.status().as_u16() {
            200 | 201 => Ok(Stored::Created),
            409 | 412 => Ok(Stored::Exists),
            status => Err(outage(format!("PUT answered {status}"))),
        }
    }

    pub async fn get(&self, project: &str, name: &str) -> Result<Option<Vec<u8>>, SyncError> {
        let key = object_key(project, name);
        let url = GetObject::new(&self.bucket, Some(&self.credentials), &key)
            .sign(Duration::from_secs(SIGN_SECONDS));
        let response = answered(self.http.get(url)).await?;
        match response.status().as_u16() {
            200 => Ok(Some(response.bytes().await.map_err(lost)?.to_vec())),
            404 => Ok(None),
            status => Err(outage(format!("GET answered {status}"))),
        }
    }

    /// The objects of one project, a page at a time.
    pub async fn list(&self, project: &str, after: Option<&str>) -> Result<Page, SyncError> {
        let prefix = object_key(project, "");
        let mut action = GetObject::new(&self.bucket, Some(&self.credentials), "");
        action.query_mut().insert("list-type", "2");
        action.query_mut().insert("prefix", prefix.clone());
        if let Some(after) = after {
            action.query_mut().insert("start-after", after);
        }
        let url = action.sign(Duration::from_secs(SIGN_SECONDS));
        let response = answered(self.http.get(url)).await?;
        match response.status().as_u16() {
            200 => page(&prefix, &response.text().await.map_err(lost)?),
            status => Err(outage(format!("LIST answered {status}"))),
        }
    }

    pub async fn delete(&self, project: &str, name: &str) -> Result<(), SyncError> {
        let key = object_key(project, name);
        let url = DeleteObject::new(&self.bucket, Some(&self.credentials), &key)
            .sign(Duration::from_secs(SIGN_SECONDS));
        let response = self.http.delete(url).send().await.map_err(lost)?;
        match response.status().as_u16() {
            200 | 204 | 404 => Ok(()),
            status => Err(outage(format!("DELETE answered {status}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_layout_is_objects_project_sha256() {
        assert_eq!(
            object_key("p-a", &"a".repeat(64)),
            format!("objects/p-a/{}", "a".repeat(64))
        );
    }

    #[test]
    fn a_bad_endpoint_is_reported_at_construction() {
        let config = S3Config {
            endpoint: "not a url".to_string(),
            bucket: "b".to_string(),
            access_key: "k".to_string(),
            secret_key: "s".to_string(),
        };
        let transport = Transport::new(false, None).expect("transport");
        assert!(ObjectStore::new(&config, &transport).is_err());
    }
}
