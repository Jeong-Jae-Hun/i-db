//! RDS IAM 인증 토큰. `aws rds generate-db-auth-token` 과 같은 SigV4 사전 서명 URL(서비스 `rds-db`)에서 `https://` 를 뗀 글이다.
//! 토큰은 15분 동안 접속할 때만 검사되므로 연결을 새로 열 때마다 만들고 담아 두지 않는다. 자격 증명 공급자만 풀이 들고 있다.

use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SignatureLocation, SigningSettings, sign};
use idb_core::connstore::query_escape;
use idb_core::project::Conn;

use crate::Error;

/// 접속에도 프로필에도 리전이 없을 때 쓴다. MCO RDS 가 모두 서울 리전이다
const DEFAULT_REGION: &str = "ap-northeast-2";

pub(crate) struct Iam {
    creds: SharedCredentialsProvider,
    region: String,
    host: String,
    port: u16,
}

impl Iam {
    /// 접속의 프로필(없으면 기본 체인)로 자격 증명 공급자를 만든다. credential_process 는 토큰을 만들 때 처음 부른다.
    pub(crate) async fn load(c: &Conn, port: u16) -> Result<Iam, Error> {
        let cfg = crate::aws::sdk_config(c).await;
        let creds = cfg
            .credentials_provider()
            .ok_or_else(|| Error::msg(format!("{}: rds iam: no aws credentials provider", c.name)))?;
        Ok(Iam {
            creds,
            region: cfg.region().map_or(DEFAULT_REGION.into(), |r| r.to_string()),
            // RDS 는 별칭(CNAME) 이름으로 서명한 토큰을 거절하고 엔드포인트 이름으로 서명한 토큰만 받는다(R76.5)
            host: if c.signing_host.is_empty() {
                crate::dns::lookup_cname(&c.host).await.unwrap_or_else(|| c.host.clone())
            } else {
                c.signing_host.clone()
            },
            port: if c.signing_port == 0 { port } else { c.signing_port },
        })
    }

    pub(crate) async fn token(&self, user: &str) -> Result<String, Error> {
        let creds = self.creds.provide_credentials().await.map_err(|e| {
            Error::msg(format!(
                "rds iam: aws credentials: {} {}",
                crate::aws::chain_text(&e),
                crate::aws::LOGIN_HINT
            ))
        })?;
        presign(&creds, &self.region, &self.host, self.port, user, SystemTime::now())
    }
}

fn presign(creds: &Credentials, region: &str, host: &str, port: u16, user: &str, time: SystemTime) -> Result<String, Error> {
    let signing_err = |e: &(dyn std::error::Error + 'static)| Error::msg(format!("rds iam: sign: {}", crate::aws::chain_text(e)));
    let mut settings = SigningSettings::default();
    settings.signature_location = SignatureLocation::QueryParams;
    settings.expires_in = Some(Duration::from_secs(900));
    let identity = creds.clone().into();
    let params = aws_sigv4::sign::v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("rds-db")
        .time(time)
        .settings(settings)
        .build()
        .map_err(|e| signing_err(&e))?
        .into();
    let base = format!("{host}:{port}/?Action=connect&DBUser={}", query_escape(user));
    let url = format!("https://{base}");
    let signable = SignableRequest::new("GET", &url, std::iter::empty(), SignableBody::Bytes(&[])).map_err(|e| signing_err(&e))?;
    let (instructions, _) = sign(signable, &params).map_err(|e| signing_err(&e))?.into_parts();
    let query: String = instructions
        .params()
        .iter()
        .map(|(k, v)| format!("&{k}={}", query_escape(v)))
        .collect();
    Ok(base + &query)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn 토큰은_aws_cli_generate_db_auth_token_과_같다() {
        let creds = Credentials::new(
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            Some("FQoG/Zm9v+YmFy=".into()),
            None,
            "test",
        );
        let host = "stg-mp-20241129-cluster.cluster-c1edxqlsrmy1.ap-northeast-2.rds.amazonaws.com";
        // 2026-12-02T03:04:05Z. aws-cli 2.36 로 같은 시각에 만든 토큰과 서명까지 같다
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_180_645);
        let token = presign(&creds, "ap-northeast-2", host, 5432, "jhj@marpple.com", time).unwrap();
        let (head, query) = token.split_once("/?").unwrap();
        assert_eq!(head, format!("{host}:5432"));
        let got: BTreeSet<&str> = query.split('&').collect();
        let want = BTreeSet::from([
            "Action=connect",
            "DBUser=jhj%40marpple.com",
            "X-Amz-Algorithm=AWS4-HMAC-SHA256",
            "X-Amz-Credential=AKIDEXAMPLE%2F20261202%2Fap-northeast-2%2Frds-db%2Faws4_request",
            "X-Amz-Date=20261202T030405Z",
            "X-Amz-Expires=900",
            "X-Amz-SignedHeaders=host",
            "X-Amz-Security-Token=FQoG%2FZm9v%2BYmFy%3D",
            "X-Amz-Signature=36ccb833670f4f60b8b65f5f5296773f87a23001f772920a923cc2147d2cfb9f",
        ]);
        assert_eq!(got, want);
    }
}
