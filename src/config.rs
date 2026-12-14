use anyhow::{Context, Result, bail};
use std::{collections::HashSet, net::IpAddr};

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub trusted_proxy_ips: HashSet<IpAddr>,
    pub public_write_app_tokens: HashSet<String>,
    pub write_token: Option<String>,
    pub auth_token: String,
    pub noencrypt_auth_token: String,
    pub encrypt_token: String,
    pub app_id: String,
    pub app_key: String,
    pub bind_addr: String,
    pub openlark_base_url: String,
}

impl AppConfig {
    pub fn from_env() -> Result<Self> {
        dotenvy::dotenv().ok();

        let config = Self {
            trusted_proxy_ips: std::env::var("TRUSTED_PROXY_IPS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|ip| !ip.is_empty())
                .map(|ip| ip.parse::<IpAddr>().map(|addr| addr.to_canonical()))
                .collect::<Result<_, _>>()
                .context("TRUSTED_PROXY_IPS 应为逗号分隔的代理 IP 地址")?,
            public_write_app_tokens: parse_public_apps(
                &std::env::var("PUBLIC_WRITE_APP_TOKENS").unwrap_or_default(),
            )?,
            write_token: std::env::var("writeToken")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            auth_token: required_env("authToken")?,
            noencrypt_auth_token: required_env("noencrypt_authToken")?,
            encrypt_token: required_env("encryptToken")?,
            app_id: required_env("APP_ID")?,
            app_key: required_env("APP_KEY")?,
            bind_addr: std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned()),
            openlark_base_url: std::env::var("OPENLARK_BASE_URL")
                .unwrap_or_else(|_| "https://open.feishu.cn".to_owned()),
        };

        if let Some(token) = &config.write_token
            && (token.trim().len() < 16
                || token == &config.auth_token
                || token == &config.noencrypt_auth_token)
        {
            bail!("writeToken 至少需要 16 个字符且不能与读取令牌相同");
        }
        if config.auth_token.len() < 16 {
            bail!("authToken 至少需要 16 个字符");
        }
        if config.noencrypt_auth_token.len() < 16 {
            bail!("noencrypt_authToken 至少需要 16 个字符");
        }
        if config.auth_token == config.noencrypt_auth_token {
            bail!("authToken 与 noencrypt_authToken 不能相同");
        }
        if config.encrypt_token.len() < 8 {
            bail!("encryptToken 至少需要 8 个字符");
        }

        Ok(config)
    }
}

fn parse_public_apps(raw: &str) -> Result<HashSet<String>> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| {
            if !crate::valid_id(item) {
                bail!("PUBLIC_WRITE_APP_TOKENS 应为逗号分隔的 app_token");
            }
            Ok(item.to_owned())
        })
        .collect()
}

fn required_env(name: &str) -> Result<String> {
    let value = std::env::var(name).with_context(|| format!("缺少环境变量 {name}"))?;
    if value.trim().is_empty() {
        bail!("环境变量 {name} 不能为空");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_apps_require_exact_tokens() {
        assert!(parse_public_apps(" , ").unwrap().is_empty());
        assert!(parse_public_apps("*").is_err());
        assert!(parse_public_apps("base:tbl").is_err());
        let apps = parse_public_apps("a, b, a").unwrap();
        assert_eq!(apps, HashSet::from(["a".into(), "b".into()]));
    }
}
