use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use serde_json::json;

use crate::app::{App, RuntimeState};
use crate::chamber::github::{DeploymentCheckout, is_commit, repository_url, valid_component};
use crate::http_types::{Request, Response};

const ISSUER: &str = "https://token.actions.githubusercontent.com";
const JWKS_URL: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
const KEYS_TTL: Duration = Duration::from_secs(300);
const KEY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    audience: String,
    chambers: HashMap<String, Binding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    repository: String,
    repository_id: u64,
    branch: String,
    workflow: String,
}

struct Target {
    binding: Binding,
    lock: Mutex<()>,
}

pub(crate) struct Deployments {
    targets: HashMap<String, Target>,
    chamber_root: PathBuf,
    validation: Validation,
    keys: Mutex<KeyCache>,
}

#[derive(Default)]
struct KeyCache {
    keys: Option<JwkSet>,
    refreshed: Option<Instant>,
    attempted: Option<Instant>,
}

#[derive(Deserialize)]
struct Claims {
    repository: String,
    repository_id: String,
    #[serde(rename = "ref")]
    git_ref: String,
    workflow_ref: String,
    event_name: String,
    sha: String,
    run_id: String,
}

impl Binding {
    fn permits(&self, claims: &Claims, commit: &str) -> bool {
        let git_ref = format!("refs/heads/{}", self.branch);
        claims.repository.eq_ignore_ascii_case(&self.repository)
            && claims.repository_id.parse::<u64>().ok() == Some(self.repository_id)
            && claims.git_ref == git_ref
            && claims.workflow_ref == format!("{}/{}@{git_ref}", claims.repository, self.workflow)
            && matches!(claims.event_name.as_str(), "push" | "workflow_dispatch")
            && claims.sha == commit
            && claims.run_id.parse::<u64>().is_ok()
    }
}

impl Deployments {
    pub(crate) fn load(path: &Path, chamber_root: &Path) -> io::Result<Self> {
        let invalid = |message: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {message}", path.display()),
            )
        };
        let settings: Settings = toml::from_str(&fs::read_to_string(path)?)
            .map_err(|error| invalid(&error.to_string()))?;
        if settings.audience.trim().is_empty() {
            return Err(invalid("deployment audience must not be empty"));
        }
        let mut targets = HashMap::new();
        for (name, binding) in settings.chambers {
            let canonical_repository = format!("https://github.com/{}.git", binding.repository);
            let workflow = binding.workflow.strip_prefix(".github/workflows/");
            if !valid_component(&name)
                || name.starts_with('.')
                || repository_url(&binding.repository).as_ref() != Ok(&canonical_repository)
                || binding.repository_id == 0
                || !workflow.is_some_and(|file| {
                    valid_component(file) && (file.ends_with(".yml") || file.ends_with(".yaml"))
                })
            {
                return Err(invalid(&format!("invalid deployment binding for {name}")));
            }
            crate::chamber::github::check_deployment_branch(&binding.branch)
                .map_err(|error| invalid(&format!("{name}: {error}")))?;
            targets.insert(
                name,
                Target {
                    binding,
                    lock: Mutex::new(()),
                },
            );
        }

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[settings.audience]);
        validation.set_required_spec_claims(&["iss", "aud", "exp", "nbf"]);
        validation.validate_nbf = true;
        validation.leeway = 10;

        Ok(Self {
            targets,
            chamber_root: chamber_root.to_owned(),
            validation,
            keys: Mutex::default(),
        })
    }

    fn authenticate(&self, token: &str) -> Result<Claims, &'static str> {
        let header = decode_header(token).map_err(|_| "401 Unauthorized")?;
        if header.alg != Algorithm::RS256 {
            return Err("401 Unauthorized");
        }
        let id = header.kid.ok_or("401 Unauthorized")?;
        let key = self
            .keys
            .lock()
            .map_err(|_| "503 Service Unavailable")?
            .decoding_key(&id)?;
        decode::<Claims>(token, &key, &self.validation)
            .map(|data| data.claims)
            .map_err(|_| "401 Unauthorized")
    }

    pub(crate) fn handle(
        &self,
        request: &Request,
        name: &str,
        app: &App,
        runtime: &Mutex<RuntimeState>,
    ) -> Response {
        let Some(target) = self.targets.get(name) else {
            return disabled();
        };
        if request.method != "POST" {
            return error("405 Method Not Allowed", "部署端点只支持 POST。");
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Input {
            commit: String,
        }
        let input = match serde_json::from_slice::<Input>(&request.body) {
            Ok(input) if is_commit(&input.commit) => input,
            _ => return error("400 Bad Request", "commit 必须是完整的小写 Git SHA。"),
        };
        let Some(token) = request.headers.get("authorization").and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            (scheme.eq_ignore_ascii_case("Bearer") && valid_token(token, 16_384)).then_some(token)
        }) else {
            return error("401 Unauthorized", "需要 GitHub Actions OIDC 令牌。");
        };
        let claims = match self.authenticate(token) {
            Ok(claims) => claims,
            Err("401 Unauthorized") => return error("401 Unauthorized", "OIDC 令牌无效。"),
            Err(status) => return error(status, "无法验证 GitHub OIDC 令牌。"),
        };
        if !target.binding.permits(&claims, &input.commit) {
            return error(
                "403 Forbidden",
                "此 workflow 无权部署该 Chamber 或 commit。",
            );
        }
        let git_token = request
            .headers
            .get("x-formicary-github-token")
            .map(String::as_str);
        if git_token.is_some_and(|token| !valid_token(token, 2_048)) {
            return error("400 Bad Request", "GitHub 下载令牌格式无效。");
        }
        let response = self.deploy(target, name, &input.commit, git_token, app, runtime);
        eprintln!(
            "GitHub Actions deploy chamber={name} commit={} run_id={} status={}",
            input.commit, claims.run_id, response.status
        );
        response
    }

    fn deploy(
        &self,
        target: &Target,
        name: &str,
        commit: &str,
        git_token: Option<&str>,
        app: &App,
        runtime: &Mutex<RuntimeState>,
    ) -> Response {
        let Ok(_deployment) = target.lock.try_lock() else {
            return error("409 Conflict", "该 Chamber 正在部署，请稍后重试。");
        };
        let baseline = match current_version(runtime, name) {
            Ok(version) => version,
            Err(response) => return response,
        };
        if baseline.as_deref() == Some(commit) {
            return result("unchanged", commit);
        }
        let checkout = match DeploymentCheckout::download(
            &self.chamber_root,
            &target.binding.repository,
            &target.binding.branch,
            commit,
            git_token,
        ) {
            Ok(Some(checkout)) => checkout,
            Ok(None) => return result("skipped", commit),
            Err(reason) => return error("502 Bad Gateway", &reason),
        };
        let Ok(mut state) = runtime.lock() else {
            return error("503 Service Unavailable", "Chamber 状态不可用。");
        };
        let current = state.chambers.deployment_version(name);
        if current.as_ref() != Ok(&baseline) {
            return error(
                "409 Conflict",
                "下载期间 Chamber 版本发生变化，请重新运行部署。",
            );
        }
        match state.chambers.install_deployment(
            name,
            &checkout.directory(),
            baseline.is_some(),
            app,
        ) {
            Ok(()) => result("deployed", commit),
            Err(reason) => error("422 Unprocessable Entity", &reason),
        }
    }
}

impl KeyCache {
    fn decoding_key(&mut self, id: &str) -> Result<DecodingKey, &'static str> {
        let fresh = self.refreshed.is_some_and(|last| last.elapsed() < KEYS_TTL);
        let known = self
            .keys
            .as_ref()
            .is_some_and(|keys| keys.find(id).is_some());
        if (!fresh || !known)
            && !self
                .attempted
                .is_some_and(|last| last.elapsed() < KEY_REFRESH_INTERVAL)
        {
            self.attempted = Some(Instant::now());
            let keys = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .and_then(|client| client.get(JWKS_URL).send())
                .and_then(reqwest::blocking::Response::error_for_status)
                .and_then(|response| response.json::<JwkSet>());
            if let Ok(keys) = keys {
                self.keys = Some(keys);
                self.refreshed = Some(Instant::now());
            }
        }
        if !self.refreshed.is_some_and(|last| last.elapsed() < KEYS_TTL) {
            return Err("503 Service Unavailable");
        }
        self.keys
            .as_ref()
            .and_then(|keys| keys.find(id))
            .and_then(|key| DecodingKey::from_jwk(key).ok())
            .ok_or("401 Unauthorized")
    }
}

fn valid_token(token: &str, max_length: usize) -> bool {
    !token.is_empty()
        && token.len() <= max_length
        && token.bytes().all(|byte| byte.is_ascii_graphic())
}

fn current_version(runtime: &Mutex<RuntimeState>, name: &str) -> Result<Option<String>, Response> {
    runtime
        .lock()
        .map_err(|_| error("503 Service Unavailable", "Chamber 状态不可用。"))?
        .chambers
        .deployment_version(name)
        .map_err(|message| error("409 Conflict", &message))
}

pub(crate) fn target_name(path: &str) -> Option<&str> {
    let name = path
        .strip_prefix("/api/chambers/")?
        .strip_suffix("/deploy")?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

pub(crate) fn disabled() -> Response {
    error("404 Not Found", "该 Chamber 未启用自动部署。")
}

fn result(status: &str, commit: &str) -> Response {
    let mut response = Response::json("200 OK", json!({"status": status, "commit": commit}));
    response.headers.push("Cache-Control: no-store".into());
    response
}

fn error(status: &'static str, message: &str) -> Response {
    let mut response = Response::json(status, json!({"error": message}));
    response.headers.push("Cache-Control: no-store".into());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode, get_current_timestamp};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const AUDIENCE: &str = "https://formicary.example.com";
    const TEST_KEYS: &str = r#"{"keys":[{"kty":"RSA","kid":"test","n":"2WqDMML9l9WzrR7PDvldtWA7Fl3mZsifB50RWlLzO7r9ZJuB-E5m7bPwvLkz4YLwvYGkgnhuZ80z-I7CqcCxCVQVNqB_sin9DH64nz0_qnKd7QjEBlEzrTfrMv0H_5uajmysTULUsTizC7k9108aLj0rPaInlOLDCKDehvvkwGgU7YuRpvVYWALflnR0fhJVyM5oNpk26J88c0dZqdPnSqhxlLJJHuS3MmSOTSKQPLe1ApRq8wm1JgS4WnaWIqxLh5Miq1FuYY-SscSP2YEqNVhFVyYaDwURJHV764tqZ6q8i4JiqdCpD2hkoXzz-1UQ9nTV5gfo2Ofb36Xc8f1zNw","e":"AQAB"}]}"#;

    fn settings() -> Deployments {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[AUDIENCE]);
        validation.set_required_spec_claims(&["iss", "aud", "exp", "nbf"]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        Deployments {
            targets: HashMap::new(),
            chamber_root: PathBuf::new(),
            validation,
            keys: Mutex::new(KeyCache {
                keys: Some(serde_json::from_str(TEST_KEYS).unwrap()),
                refreshed: Some(Instant::now()),
                attempted: Some(Instant::now()),
            }),
        }
    }

    fn signed(mut adjust: impl FnMut(&mut serde_json::Value)) -> String {
        let now = get_current_timestamp();
        let mut claims = json!({
            "iss": ISSUER,
            "aud": AUDIENCE,
            "exp": now + 300,
            "nbf": now - 60,
            "repository": "owner/repo",
            "repository_id": "123",
            "ref": "refs/heads/main",
            "workflow_ref": "owner/repo/.github/workflows/deploy.yml@refs/heads/main",
            "event_name": "push",
            "sha": COMMIT,
            "run_id": "456",
        });
        adjust(&mut claims);
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test".into());
        let key = EncodingKey::from_rsa_der(include_bytes!("../tests/fixtures/oidc-test-rsa.der"));
        encode(&header, &claims, &key).unwrap()
    }

    #[test]
    fn verifies_oidc_signature_audience_issuer_and_validity_window() {
        let deployments = settings();
        assert!(deployments.authenticate(&signed(|_| {})).is_ok());
        for (field, value) in [
            ("aud", json!("https://another-instance.example.com")),
            ("iss", json!("https://another-issuer.example.com")),
            ("exp", json!(get_current_timestamp() - 1)),
            ("nbf", json!(get_current_timestamp() + 60)),
        ] {
            let token = signed(|claims| claims[field] = value.clone());
            assert_eq!(
                deployments.authenticate(&token).err(),
                Some("401 Unauthorized")
            );
        }

        let token = signed(|_| {});
        let (payload, signature) = token.rsplit_once('.').unwrap();
        let prefix = if signature.starts_with('a') { 'b' } else { 'a' };
        let invalid = format!("{payload}.{prefix}{}", &signature[1..]);
        assert_eq!(
            deployments.authenticate(&invalid).err(),
            Some("401 Unauthorized")
        );
    }

    #[test]
    fn requires_the_bound_repository_branch_workflow_event_and_commit() {
        let binding = Binding {
            repository: "owner/repo".into(),
            repository_id: 123,
            branch: "main".into(),
            workflow: ".github/workflows/deploy.yml".into(),
        };
        let deployments = settings();
        let claims = deployments.authenticate(&signed(|_| {})).unwrap();
        assert!(binding.permits(&claims, COMMIT));
        assert!(!binding.permits(&claims, &"0".repeat(40)));
        for (field, value) in [
            ("repository", "other/repo"),
            ("repository_id", "321"),
            ("ref", "refs/heads/other"),
            (
                "workflow_ref",
                "owner/repo/.github/workflows/other.yml@refs/heads/main",
            ),
            ("event_name", "pull_request_target"),
        ] {
            let token = signed(|claims| claims[field] = json!(value));
            assert!(!binding.permits(&deployments.authenticate(&token).unwrap(), COMMIT));
        }
    }
}
