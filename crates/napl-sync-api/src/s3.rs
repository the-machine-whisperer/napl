use crate::transport::Transport;
use crate::wire::{unavailable, SyncError};
use rusty_s3::actions::{DeleteObject, GetObject, PutObject, S3Action};
use rusty_s3::{Bucket, Credentials, UrlStyle};
use std::time::Duration;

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

#[derive(Clone)]
pub struct ObjectStore {
    bucket: Bucket,
    credentials: Credentials,
    http: reqwest::Client,
}

pub fn object_key(project: &str, name: &str) -> String {
    format!("objects/{project}/{name}")
}

fn outage(error: impl std::fmt::Display) -> SyncError {
    unavailable(format!("object storage: {error}"))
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
        let response = self
            .http
            .put(url)
            .header("if-none-match", "*")
            .body(bytes)
            .send()
            .await
            .map_err(outage)?;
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
        let response = self.http.get(url).send().await.map_err(outage)?;
        match response.status().as_u16() {
            200 => Ok(Some(response.bytes().await.map_err(outage)?.to_vec())),
            404 => Ok(None),
            status => Err(outage(format!("GET answered {status}"))),
        }
    }

    pub async fn delete(&self, project: &str, name: &str) -> Result<(), SyncError> {
        let key = object_key(project, name);
        let url = DeleteObject::new(&self.bucket, Some(&self.credentials), &key)
            .sign(Duration::from_secs(SIGN_SECONDS));
        let response = self.http.delete(url).send().await.map_err(outage)?;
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
