//! 접속 비밀번호를 AWS Secrets Manager 에서 읽는다(R77). 서비스 비밀은 env 묶음이라 비밀번호만 꺼내 프로세스 메모리에 둔다.
//! 같은 비밀·키·프로필·리전은 한 번만 읽고, 읽은 비밀번호는 오류 글 가림(R3.5·R58.3)에 더한다.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use aws_config::Region;
use aws_credential_types::provider::ProvideCredentials;
use idb_core::project::Conn;

use crate::Error;
use crate::aws::{LOGIN_HINT, chain_text, sdk_err};

/// 접속에도 프로필에도 리전이 없을 때 쓴다. MCO 비밀이 모두 서울 리전이다
const DEFAULT_REGION: &str = "ap-northeast-2";
const URL_SCHEMES: [&str; 4] = ["postgres://", "postgresql://", "redis://", "rediss://"];

/// (프로필, 리전, `<ID>[#<키>]`) → 비밀번호
type Key = (String, String, String);
static CACHE: LazyLock<Mutex<HashMap<Key, String>>> = LazyLock::new(Default::default);

fn cache_key(c: &Conn) -> Key {
    (c.secret_profile.clone(), c.secret_region.clone(), c.secret.clone())
}

/// 비밀번호를 채운 접속 사본이다. c.secret 이 비면 그대로 복제한다.
pub async fn resolve(c: &Conn) -> Result<Conn, Error> {
    let mut c = c.clone();
    if c.secret.is_empty() {
        return Ok(c);
    }
    let key = cache_key(&c);
    let cached = CACHE.lock().unwrap().get(&key).cloned();
    c.password = match cached {
        Some(pw) => pw,
        None => {
            let (id, field) = match c.secret.split_once('#') {
                Some((id, field)) => (id, Some(field)),
                None => (c.secret.as_str(), None),
            };
            // aws-config 설정 읽기 future 가 커서 힙에 둔다(pg/mod.rs Iam::load 와 같은 까닭)
            let pw = Box::pin(fetch(&c, id, field))
                .await
                .map_err(|e| Error::msg(format!("{}: aws secret {id}: {e}", c.name)))?;
            CACHE.lock().unwrap().insert(key, pw.clone());
            pw
        }
    };
    Ok(c)
}

/// 인증이 실패한 접속의 비밀번호를 버려 다음 연결에서 다시 읽게 한다(R77.3).
pub(crate) fn forget(c: &Conn) {
    if !c.secret.is_empty() {
        CACHE.lock().unwrap().remove(&cache_key(c));
    }
}

/// s 에서 지금까지 읽은 비밀번호를 모두 지운다.
pub fn redact(s: &str) -> String {
    CACHE
        .lock()
        .unwrap()
        .values()
        .fold(s.to_string(), |out, pw| idb_core::redact::redact(&out, pw))
}

async fn fetch(c: &Conn, id: &str, field: Option<&str>) -> Result<String, String> {
    let aws = Conn {
        profile: c.secret_profile.clone(),
        region: c.secret_region.clone(),
        ..Default::default()
    };
    let cfg = crate::aws::sdk_config(&aws).await;
    let provider = cfg
        .credentials_provider()
        .ok_or_else(|| format!("aws credentials: no credentials provider {LOGIN_HINT}"))?;
    let creds = provider
        .provide_credentials()
        .await
        .map_err(|e| format!("aws credentials: {} {LOGIN_HINT}", chain_text(&e)))?;
    let mut conf = aws_sdk_secretsmanager::config::Builder::from(&cfg).credentials_provider(creds);
    if cfg.region().is_none() {
        conf = conf.region(Region::new(DEFAULT_REGION));
    }
    let out = aws_sdk_secretsmanager::Client::from_conf(conf.build())
        .get_secret_value()
        .secret_id(id)
        .send()
        .await
        .map_err(|e| sdk_err(e).text())?;
    let value = out.secret_string().ok_or("secret has no string value")?;
    pick(value, field)
}

/// 비밀값에서 비밀번호를 꺼낸다(R77.2). 오류 글에는 키 이름만 싣고 값은 싣지 않는다.
fn pick(value: &str, field: Option<&str>) -> Result<String, String> {
    let name = field.unwrap_or("password");
    let v = match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(value) {
        Ok(m) => m
            .get(name)
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("key {name} not found"))?
            .to_string(),
        Err(_) if field.is_some() => return Err(format!("key {name}: secret is not a json object")),
        Err(_) => value.to_string(),
    };
    if !URL_SCHEMES.iter().any(|s| v.starts_with(s)) {
        return Ok(v);
    }
    url::Url::parse(&v)
        .ok()
        .and_then(|u| {
            u.password()
                .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy().into_owned())
        })
        .filter(|p| !p.is_empty())
        .ok_or_else(|| format!("key {name}: url has no password"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 키가_있으면_JSON_의_그_값_URL_이면_디코딩한_비밀번호만() {
        let v = r#"{"BE__REDIS_URL":"redis://:p%40ss@host:6379","DATABASE_URL":"postgresql://app:pw%2F1@h:5432/db","PLAIN":"raw"}"#;
        assert_eq!(pick(v, Some("BE__REDIS_URL")), Ok("p@ss".into()));
        assert_eq!(pick(v, Some("DATABASE_URL")), Ok("pw/1".into()));
        assert_eq!(pick(v, Some("PLAIN")), Ok("raw".into()));
        assert_eq!(pick("rediss://:x@h:6379", None), Ok("x".into()));
    }

    #[test]
    fn 키가_없으면_JSON_password_JSON_이_아니면_전체() {
        assert_eq!(pick(r#"{"username":"u","password":"pw"}"#, None), Ok("pw".into()));
        assert_eq!(pick("plain-secret", None), Ok("plain-secret".into()));
    }

    #[test]
    fn 키가_없거나_URL_에_비밀번호가_없으면_키_이름만_담은_오류() {
        let v = r#"{"DATABASE_URL":"postgres://app@h:5432/db","password_x":"hunter2"}"#;
        assert_eq!(pick(v, Some("NOPE")), Err("key NOPE not found".into()));
        assert_eq!(pick(v, None), Err("key password not found".into()));
        assert_eq!(pick(v, Some("DATABASE_URL")), Err("key DATABASE_URL: url has no password".into()));
        assert_eq!(pick("hunter2", Some("K")), Err("key K: secret is not a json object".into()));
    }

    #[test]
    fn 읽은_비밀번호는_가림에_더하고_버리면_빠진다() {
        let c = Conn {
            secret: "test/redact#K".into(),
            ..Default::default()
        };
        CACHE.lock().unwrap().insert(cache_key(&c), "s3cr3t-r77".into());
        assert_eq!(redact("auth s3cr3t-r77 failed"), "auth *** failed");
        forget(&c);
        assert_eq!(redact("auth s3cr3t-r77 failed"), "auth s3cr3t-r77 failed");
    }
}
