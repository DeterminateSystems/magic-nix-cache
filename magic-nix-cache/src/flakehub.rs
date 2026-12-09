use crate::env::Environment;
use crate::error::{Error, Result};
use anyhow::Context;
use attic::cache::CacheName;
use attic::nix_store::{NixStore, StorePath};
use attic_client::push::{PushSession, PushSessionConfig};
use attic_client::{
    api::ApiClient,
    config::ServerConfig,
    push::{PushConfig, Pusher},
};

use reqwest::header::HeaderValue;
use reqwest::Url;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

const USER_AGENT: &str = "magic-nix-cache";

pub struct State {
    #[allow(dead_code)]
    pub substituter: Url,

    pub push_session: PushSession,
}

pub async fn init_cache(
    environment: Environment,
    flakehub_api_server: &Url,
    flakehub_cache_server: &Url,
    flakehub_flake_name: &Option<String>,
    store: Arc<NixStore>,
    auth_method: &super::FlakeHubAuthSource,
) -> Result<State> {
    let http_client = reqwest::Client::builder().user_agent(USER_AGENT).build()?;

    let (flakehub_login, flakehub_password) = match auth_method {
        super::FlakeHubAuthSource::DeterminateNixd => (
            "flakehub".to_owned(),
            read_determinate_token(Path::new(crate::DETERMINATE_TOKEN_PATH)).await?,
        ),
        super::FlakeHubAuthSource::GitHubActions => (
            "flakehub".to_owned(),
            get_github_actions_token(&http_client, flakehub_api_server).await?,
        ),
        super::FlakeHubAuthSource::Netrc(auth_path) => {
            let NetrcInfo {
                netrc,
                flakehub_cache_server_hostname,
                flakehub_login,
                flakehub_password,
            } = extract_info_from_netrc(auth_path, flakehub_api_server, flakehub_cache_server)
                .await?;

            if !netrc
                .machines
                .iter()
                .any(|machine| machine.name.as_ref() == Some(&flakehub_cache_server_hostname))
            {
                let mut netrc_file = tokio::fs::OpenOptions::new()
                    .create(false)
                    .append(true)
                    .open(auth_path)
                    .await
                    .map_err(|e| {
                        Error::Internal(format!(
                            "Failed to open {} for appending: {}",
                            auth_path.display(),
                            e
                        ))
                    })?;

                netrc_file
                    .write_all(
                        format!(
                            "\nmachine {flakehub_cache_server_hostname} login {flakehub_login} password {flakehub_password}\n\n",
                        )
                        .as_bytes(),
                    )
                    .await
                    .map_err(|e| {
                        Error::Internal(format!(
                            "Failed to write credentials to {}: {}",
                            auth_path.display(),
                            e
                        ))
                    })?;
            }

            (flakehub_login, SecretString::from(flakehub_password))
        }
    };

    let server_config = ServerConfig {
        endpoint: flakehub_cache_server.to_string(),
        token: Some(attic_client::config::ServerTokenConfig::Raw {
            token: flakehub_password.expose_secret().to_owned(),
        }),
    };
    let api = ApiClient::from_server_config(server_config)?;

    // Periodically refresh JWT when not in GitLab CI (which doesn't have a way for us to request a
    // new token). If we're running in GitHub or Buildkite, and the auth source is determinate-nixd,
    // we'll refresh the auth info whenever the token file is rewritten.
    if !environment.is_gitlab_ci() {
        match auth_method {
            super::FlakeHubAuthSource::Netrc(_) | super::FlakeHubAuthSource::GitHubActions => {
                if environment.is_github_actions() {
                    let netrc_path = if let super::FlakeHubAuthSource::Netrc(path) = auth_method {
                        Some(path.to_path_buf())
                    } else {
                        None
                    };

                    tokio::task::spawn(refresh_github_actions_jwt_worker(
                        netrc_path,
                        flakehub_password.clone(),
                        api.clone(),
                        http_client.clone(),
                        flakehub_api_server.clone(),
                    ));
                } else {
                    tracing::warn!(
                        "not running in GitHub Actions -- netrc auth source will not be refreshed!"
                    );
                }
            }
            crate::FlakeHubAuthSource::DeterminateNixd => {
                let api_clone = api.clone();
                let auth_path = PathBuf::from(crate::DETERMINATE_TOKEN_PATH);

                let initial_meta = tokio::fs::metadata(&auth_path).await.map_err(|e| {
                    Error::Io(e, format!("getting metadata of {}", auth_path.display()))
                })?;
                let initial_inode = initial_meta.ino();

                tokio::task::spawn(refresh_determinate_token_worker(
                    auth_path,
                    initial_inode,
                    api_clone,
                ));
            }
        }
    } else {
        tracing::warn!(
            "running in GitLab CI -- auth cannot be refreshed, so don't take too long..."
        );
    }

    // Get the cache UUID for this project.
    let cache_name = {
        let mut url = flakehub_api_server
            .join("project")
            .map_err(|_| Error::Config(format!("bad URL '{flakehub_api_server}'")))?;

        if let Some(flakehub_flake_name) = flakehub_flake_name {
            if !flakehub_flake_name.is_empty() {
                url = flakehub_api_server
                    .join(&format!("project/{flakehub_flake_name}"))
                    .map_err(|_| Error::Config(format!("bad URL '{flakehub_api_server}'")))?;
            }
        }

        let response = http_client
            .get(url.to_owned())
            .basic_auth(flakehub_login, Some(flakehub_password.expose_secret()))
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(Error::GetCacheName(
                response.status(),
                response.text().await?,
            ));
        }

        #[derive(Deserialize)]
        struct ProjectInfo {
            organization_uuid_v7: Uuid,
            project_uuid_v7: Uuid,
        }

        let project_info = response.json::<ProjectInfo>().await?;

        format!(
            "{}:{}",
            project_info.organization_uuid_v7, project_info.project_uuid_v7,
        )
    };

    tracing::info!("Using cache {:?}", cache_name);

    let cache = unsafe { CacheName::new_unchecked(cache_name) };

    let cache_config = api.get_cache_config(&cache).await?;

    let push_config = PushConfig {
        num_workers: 5, // FIXME: use number of CPUs?
        force_preamble: false,
    };

    let mp = indicatif::MultiProgress::new();

    let push_session = Pusher::new(store, api, cache, cache_config, mp, push_config)
        .into_push_session(PushSessionConfig {
            no_closure: false,
            ignore_upstream_cache_filter: false,
        });

    Ok(State {
        substituter: flakehub_cache_server.to_owned(),
        push_session,
    })
}

async fn read_determinate_token(path: &Path) -> Result<SecretString> {
    let token = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| Error::Io(error, format!("reading token file {}", path.display())))?;
    let token = token.trim();

    if token.is_empty() {
        return Err(Error::Config("Token file is empty".to_owned()));
    }

    Ok(SecretString::from(token))
}

#[derive(Debug)]
struct NetrcInfo {
    netrc: netrc_rs::Netrc,
    flakehub_cache_server_hostname: String,
    flakehub_login: String,
    flakehub_password: String,
}

#[tracing::instrument]
async fn extract_info_from_netrc(
    netrc_path: &Path,
    flakehub_api_server: &Url,
    flakehub_cache_server: &Url,
) -> Result<NetrcInfo> {
    let netrc = {
        let mut netrc_file = File::open(netrc_path).await.map_err(|e| {
            Error::Internal(format!("Failed to open {}: {}", netrc_path.display(), e))
        })?;
        let mut netrc_contents = String::new();
        netrc_file
            .read_to_string(&mut netrc_contents)
            .await
            .map_err(|e| {
                Error::Internal(format!(
                    "Failed to read {} contents: {}",
                    netrc_path.display(),
                    e
                ))
            })?;
        netrc_rs::Netrc::parse(netrc_contents, false).map_err(Error::Netrc)?
    };

    let flakehub_netrc_entry = netrc
        .machines
        .iter()
        .find(|machine| {
            machine.name.as_ref() == flakehub_api_server.host().map(|x| x.to_string()).as_ref()
        })
        .ok_or_else(|| Error::MissingCreds(flakehub_api_server.to_string()))?
        .to_owned();

    let flakehub_cache_server_hostname = flakehub_cache_server
        .host()
        .ok_or_else(|| Error::BadUrl(flakehub_cache_server.to_owned()))?
        .to_string();
    let flakehub_login = flakehub_netrc_entry.login.ok_or_else(|| {
        Error::Config(format!(
            "netrc file does not contain a login for '{flakehub_api_server}'"
        ))
    })?;
    let flakehub_password = flakehub_netrc_entry.password.ok_or_else(|| {
        Error::Config(format!(
            "netrc file does not contain a password for '{flakehub_api_server}'"
        ))
    })?;

    Ok(NetrcInfo {
        netrc,
        flakehub_cache_server_hostname,
        flakehub_login,
        flakehub_password,
    })
}

pub async fn enqueue_paths(state: &State, store_paths: Vec<StorePath>) -> Result<()> {
    state.push_session.queue_many(store_paths)?;

    Ok(())
}

/// Refresh the GitHub Actions JWT every 2 minutes (slightly less than half of the default validity
/// period) to ensure pushing / pulling doesn't stop working.
#[tracing::instrument(skip_all)]
async fn refresh_github_actions_jwt_worker(
    netrc_path: Option<PathBuf>,
    mut github_jwt: SecretString,
    api: ApiClient,
    github_client: reqwest::Client,
    flakehub_api_server: Url,
) {
    // NOTE(cole-h): This is a workaround -- at the time of writing, GitHub Actions JWTs are only
    // valid for 5 minutes after being issued. FlakeHub uses these JWTs for authentication, which
    // means that after those 5 minutes have passed and the token is expired, FlakeHub (and by
    // extension FlakeHub Cache) will no longer allow requests using this token. However, GitHub
    // gives us a way to repeatedly request new tokens, so we utilize that and refresh the token
    // every 2 minutes (less than half of the lifetime of the token).

    // TODO(cole-h): this should probably be half of the token's lifetime ((exp - iat) / 2), but
    // getting this is nontrivial so I'm not going to do it until GitHub changes the lifetime and
    // breaks this.
    let next_refresh = std::time::Duration::from_secs(2 * 60);

    // NOTE(cole-h): we sleep until the next refresh at first because we already got a token from
    // GitHub recently, don't need to try again until we actually might need to get a new one.
    tokio::time::sleep(next_refresh).await;

    // On failure, back off exponentially (1s, 2s, 4s, ... up to 30s), resetting after a success.
    // The current token still has ~3 minutes left when a refresh first fails, so the cap keeps
    // several attempts inside that window without hammering GitHub during a longer outage.
    const INITIAL_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
    const MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(30);
    let mut retry_delay = INITIAL_RETRY_DELAY;

    loop {
        match refresh_github_actions_token(
            &github_client,
            &flakehub_api_server,
            netrc_path.as_deref(),
            github_jwt.expose_secret(),
        )
        .await
        {
            Ok(new_github_jwt) => {
                // Update this before set_token: the netrc (if any) already holds the new token,
                // so the next rewrite must search for it rather than the old one.
                github_jwt = new_github_jwt;

                match api.set_token(github_jwt.expose_secret()) {
                    Ok(()) => {
                        retry_delay = INITIAL_RETRY_DELAY;
                        tracing::debug!(
                            "Stored new token in API client, sleeping for {next_refresh:?}"
                        );
                        tokio::time::sleep(next_refresh).await;
                        continue;
                    }
                    Err(e) => {
                        tracing::error!(
                            ?e,
                            "Failed to store new JWT in API client, trying again in {retry_delay:?}"
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    ?e,
                    "Failed to get a new JWT from GitHub, trying again in {retry_delay:?}"
                );
            }
        }

        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
    }
}

#[tracing::instrument(skip_all)]
async fn get_github_actions_token(
    client: &reqwest::Client,
    flakehub_api_server: &Url,
) -> Result<SecretString> {
    // NOTE(cole-h): https://docs.github.com/en/actions/deployment/security-hardening-your-deployments/configuring-openid-connect-in-cloud-providers#requesting-the-jwt-using-environment-variables
    let runtime_token = std::env::var("ACTIONS_ID_TOKEN_REQUEST_TOKEN").map_err(|e| {
        Error::Internal(format!(
            "ACTIONS_ID_TOKEN_REQUEST_TOKEN was invalid unicode: {e}"
        ))
    })?;
    let runtime_url = std::env::var("ACTIONS_ID_TOKEN_REQUEST_URL").map_err(|e| {
        Error::Internal(format!(
            "ACTIONS_ID_TOKEN_REQUEST_URL was invalid unicode: {e}"
        ))
    })?;

    let audience = flakehub_api_server
        .host_str()
        .ok_or_else(|| Error::Config(format!("bad URL '{flakehub_api_server}'")))?;

    let token_response = client
        .request(reqwest::Method::GET, &runtime_url)
        .query(&[("audience", audience)])
        .header(
            reqwest::header::ACCEPT,
            HeaderValue::from_static("application/json;api-version=2.0"),
        )
        .header(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .bearer_auth(runtime_token)
        .send()
        .await
        .with_context(|| format!("sending request to {runtime_url}"))?;

    if let Err(e) = token_response.error_for_status_ref() {
        tracing::error!(?e, "Got error response when requesting token");
        return Err(e)?;
    }

    #[derive(serde::Deserialize)]
    struct TokenResponse {
        value: String,
    }

    let token_response: TokenResponse = token_response
        .json()
        .await
        .with_context(|| "converting response into json")?;

    Ok(SecretString::from(token_response.value))
}

#[tracing::instrument(skip_all)]
async fn refresh_github_actions_token(
    client: &reqwest::Client,
    flakehub_api_server: &Url,
    netrc_path: Option<&Path>,
    old_github_jwt: &str,
) -> Result<SecretString> {
    let new_github_jwt = get_github_actions_token(client, flakehub_api_server).await?;

    if let Some(netrc_path) = netrc_path {
        let netrc_contents = tokio::fs::read_to_string(netrc_path)
            .await
            .with_context(|| format!("failed to read {netrc_path:?} to string"))?;
        let new_netrc_contents =
            netrc_contents.replace(old_github_jwt, new_github_jwt.expose_secret());

        // NOTE(cole-h): create the temporary file right next to the real one so we don't run into
        // cross-device linking issues when renaming
        let netrc_path_tmp = netrc_path.with_extension("tmp");
        tokio::fs::write(&netrc_path_tmp, new_netrc_contents)
            .await
            .with_context(|| format!("writing new JWT to {netrc_path_tmp:?}"))?;
        tokio::fs::rename(&netrc_path_tmp, netrc_path)
            .await
            .with_context(|| format!("renaming {netrc_path_tmp:?} to {netrc_path:?}"))?;
    }

    Ok(new_github_jwt)
}

#[tracing::instrument(skip_all)]
async fn refresh_determinate_token_worker(path: PathBuf, mut inode: u64, api: ApiClient) {
    // NOTE(cole-h): This is a workaround -- at the time of writing, determinate-nixd handles the
    // GitHub Actions JWT refreshing for us, which means we don't know when this will happen. At the
    // moment, it does it roughly every 2 minutes (less than half of the total lifetime of the
    // issued token).

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| Error::Io(e, format!("getting metadata of {}", path.display())));

        let Ok(meta) = meta else {
            tracing::error!(e = ?meta);
            continue;
        };

        let current_inode = meta.ino();

        if current_inode == inode {
            tracing::debug!("current inode is the same, file didn't change");
            continue;
        }

        tracing::debug!("current inode is different, file changed");

        let flakehub_password = match read_determinate_token(&path).await {
            Ok(token) => token,
            Err(e) => {
                tracing::error!(?e, "Failed to read token file");
                continue;
            }
        };
        tracing::debug!("read auth info from token file");

        match api.set_token(flakehub_password.expose_secret()) {
            Ok(_) => {
                inode = current_inode;
                tracing::debug!("successfully set new auth token, recorded new inode");
            }
            Err(e) => {
                tracing::warn!(?e, "Failed to update auth token");
                continue;
            }
        }

        tracing::debug!("Stored new token in API client, sleeping for 3s");
    }
}
