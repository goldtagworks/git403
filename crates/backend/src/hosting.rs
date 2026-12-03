//! 호스팅 계정(키체인 토큰)과 저장소 원격의 연결: 원격 정보, 작성자 아바타, 계정 토큰 조회.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gc_core::GitBackend;
use gc_hosting::{Account, Accounts, AvatarCache, AvatarQuery, AvatarResult, Keychain, Provider, RemoteRepo};
use serde::Serialize;

use crate::util::{err, off, Res};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteInfo {
    remote: String,
    url: String,
    /// 호스트로 추정한 서비스. 모르면 None
    pub(crate) provider: Option<Provider>,
    pub(crate) repo: RemoteRepo,
    web_url: String,
    /// provider·host가 같은 연결된 계정
    pub(crate) account: Option<Account>,
}

pub(crate) struct Hosting {
    /// 계정 목록 파일 (`accounts.json`)
    path: PathBuf,
    /// 커밋 작성자 아바타 URL 캐시 (이메일 → URL, 실패 포함)
    avatars: Arc<AvatarCache>,
}

/// gix 인증용: 원격 호스트에 연결된 앱 계정의 (사용자 이름, 토큰). 저장된 토큰이 없으면 None.
#[cfg(feature = "gix")]
pub(crate) struct AccountTokens(pub Accounts<Keychain>);

#[cfg(feature = "gix")]
impl gc_core::gix_backend::TokenSource for AccountTokens {
    fn token(&self, host: &str) -> Option<(String, String)> {
        let account = self.0.list().ok()?.into_iter().find(|a| a.on_host(host))?;
        let token = self.0.token(&account).ok()??;
        Some((account.username, token))
    }
}

impl Hosting {
    pub fn new(config_dir: &Path) -> Self {
        Self { path: config_dir.join("accounts.json"), avatars: Default::default() }
    }

    pub fn accounts(&self) -> Accounts<Keychain> {
        Accounts { path: self.path.clone(), store: Keychain }
    }

    pub async fn token(&self, account: &Account) -> Res<String> {
        let (accts, account) = (self.accounts(), account.clone());
        off(move || {
            accts.token(&account).map_err(|e| e.ipc())?.ok_or_else(|| {
                gc_i18n::coded!("hosting.noSavedToken", "No saved token. Reconnect the account").json()
            })
        })
        .await
    }

    /// PR 조회용 토큰: 연결된 계정(키체인) → 없으면 `gh auth token --hostname <host>`(저장하지 않음).
    /// 계정이 없으면(None) 원격 host로 GitHub 계정을 대신 만든다.
    pub(crate) async fn pr_auth(&self, account: Option<Account>, repo: &RemoteRepo, path: Option<&str>, bound: Option<String>) -> Res<(Account, String)> {
        // 토큰은 요청 주소(account.host)와 토큰 출처(저장소 연결·gh: repo.host)가 같은 호스트일 때만 쓴다. 정규화 후 비교, http는 거절.
        let host = norm_host(&repo.host)?;
        if let Some(a) = &account {
            if norm_host(&a.host)? != host {
                return Err(gc_i18n::coded!("hosting.hostMismatch", "The account host does not match the repository host").json());
            }
        }
        let acct = Account { provider: account.as_ref().map_or(Provider::GitHub, |a| a.provider), host: host.clone(), username: account.as_ref().map(|a| a.username.clone()).unwrap_or_default() };
        // 저장소에 연결된 gh 계정 토큰이 있으면 그것이 먼저(사용자가 이 저장소에 쓰기로 고른 계정)
        let stored = match (&account, bound) {
            (_, Some(b)) => Some(b),
            // 저장된 토큰이 없으면 gh로 대신하지만, 키체인을 못 읽은 것(잠김·거부)은 그대로 알린다
            (Some(a), None) => {
                let (accts, a) = (self.accounts(), a.clone());
                off(move || accts.token(&a).map_err(|e| e.ipc())).await?
            }
            (None, None) => None,
        };
        let token = match stored.filter(|t| !t.is_empty()) {
            Some(t) => Some(t),
            None => gh_token(&acct.host, path).await?,
        };
        token.map(|t| (acct, t)).ok_or_else(|| gc_hosting::Error::NoToken.ipc())
    }

    /// PR 목록(열림, `closed`면 닫힘·머지됨) + 내 리뷰 상태 + 최근 활동(GitHub GraphQL). `me` 없으면 계정 사용자명(그것도 없으면 viewer).
    pub async fn pr_inbox(&self, account: Option<Account>, repo: &RemoteRepo, me: Option<String>, closed: bool, activity: bool, path: Option<&str>, bound: Option<String>) -> Res<Vec<gc_hosting::InboxPr>> {
        let me = me.filter(|m| !m.is_empty()).or_else(|| account.as_ref().map(|a| a.username.clone()));
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_inbox(&a, &token, repo, me.as_deref(), closed, activity).await.map_err(|e| e.ipc())
    }

    pub async fn pr_detail(&self, account: Option<Account>, repo: &RemoteRepo, number: u64, path: Option<&str>, bound: Option<String>) -> Res<gc_hosting::PrDetail> {
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_detail(&a, &token, repo, number).await.map_err(|e| e.ipc())
    }

    /// PR 리뷰 게시(GitHub REST). 토큰 경로는 `pr_inbox`와 같다. 리뷰 웹 URL을 돌려준다.
    pub async fn pr_review_submit(
        &self,
        account: Option<Account>,
        repo: &RemoteRepo,
        number: u64,
        commit_id: &str,
        event: &str,
        body: &str,
        comments: &[gc_hosting::ReviewComment],
        path: Option<&str>,
        bound: Option<String>,
    ) -> Res<String> {
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_review_submit(&a, &token, repo, number, commit_id, event, body, comments).await.map_err(|e| e.ipc())
    }

    /// PR 일반 코멘트(GitHub REST). 토큰 경로는 `pr_inbox`와 같다. 코멘트 웹 URL.
    pub async fn pr_comment(&self, account: Option<Account>, repo: &RemoteRepo, number: u64, body: &str, path: Option<&str>, bound: Option<String>) -> Res<String> {
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_comment(&a, &token, repo, number, body).await.map_err(|e| e.ipc())
    }

    /// 리뷰 제출(줄 코멘트 없음). 변경 요청·코멘트는 본문 필수. 리뷰 웹 URL.
    pub async fn pr_review(&self, account: Option<Account>, repo: &RemoteRepo, number: u64, event: gc_hosting::ReviewEvent, body: &str, path: Option<&str>, bound: Option<String>) -> Res<String> {
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_review(&a, &token, repo, number, event, body).await.map_err(|e| e.ipc())
    }

    /// 머지(상태는 여기서 다시 확인) + 선택적 원격 브랜치 삭제.
    pub async fn pr_merge(&self, account: Option<Account>, repo: &RemoteRepo, number: u64, method: gc_hosting::MergeMethod, delete_branch: bool, expected_head: &str, path: Option<&str>, bound: Option<String>) -> Res<gc_hosting::MergeResult> {
        let (a, token) = self.pr_auth(account, repo, path, bound).await?;
        gc_hosting::pr_merge(&a, &token, repo, number, method, delete_branch, expected_head).await.map_err(|e| e.ipc())
    }

    /// 저장소의 원격 URL → 서비스·owner/name·웹 URL·매칭 계정. 해석 불가한 원격(로컬 경로 등)은 뺀다.
    pub async fn remote_info(&self, git: &dyn GitBackend, repo: &Path) -> Res<Vec<RemoteInfo>> {
        let remotes = parsed_remotes(git, repo).await?;
        let accts = self.accounts();
        let accounts = off(move || accts.list().map_err(|e| e.ipc())).await?;
        Ok(remotes.into_iter().map(|(remote, url, r)| info_for(&accounts, remote, url, r)).collect())
    }

    /// 커밋 작성자 프로필 사진 URL (GitHub 원격만). origin 우선, 없으면 첫 원격. 이메일별 한 건.
    /// 키체인 토큰이 없으면 `gh_read(원격)`(프로젝트에 설정한 gh 계정), 그것도 없으면 `gh auth token`.
    pub async fn author_avatars<F, Fut>(&self, git: &dyn GitBackend, path: Option<&str>, repo: &Path, items: Vec<AvatarQuery>, gh_read: F) -> Res<Vec<AvatarResult>>
    where
        F: FnOnce(RemoteRepo) -> Fut,
        Fut: std::future::Future<Output = Option<String>>,
    {
        let mut remotes = parsed_remotes(git, repo).await?;
        remotes.sort_by_key(|(n, _, _)| n != "origin");
        let remote = remotes.into_iter().next().map(|(_, _, r)| r);
        let accts = self.accounts();
        let host = remote.as_ref().map(|r| r.host.clone());
        // 계정 파일 읽기는 블로킹이라 별도 스레드에서
        let h = host.clone();
        let accts2 = self.accounts();
        let account = off(move || Ok(h.and_then(|h| accts2.list().ok()?.into_iter().find(|a| a.provider == Provider::GitHub && a.on_host(&h))))).await?;
        // GitHub 원격이고 이메일이 전부 캐시에 있으면 키체인·gh 토큰 조회 없이 바로 돌려준다
        if remote.is_some() && (account.is_some() || host.as_deref() == Some("github.com")) {
            if let Some(r) = gc_hosting::cached_avatars(&self.avatars, &items) {
                return Ok(r);
            }
        }
        // 키체인 읽기도 블로킹
        let a = account.clone();
        let stored = off(move || Ok(a.as_ref().and_then(|a| accts.token(a).ok().flatten()))).await?;
        // 저장된 토큰이 없으면 `gh` 토큰(PR 조회와 같은 규칙). 비공개 저장소도 사진을 찾는다.
        let token = match &host {
            Some(h) if account.is_some() || h == "github.com" => {
                let r = remote.clone().expect("host는 원격에서 나온다");
                pick_token(stored, || async move {
                    match gh_read(r).await {
                        Some(t) => Some(t),
                        None => gh_token(h, path).await.ok().flatten(),
                    }
                })
                .await
            }
            _ => stored,
        };
        Ok(gc_hosting::author_avatars(&self.avatars, remote.as_ref(), account.as_ref(), token.as_deref(), &items).await)
    }
}

/// 해석된 원격 하나 → 서비스 추정·웹 URL·매칭 계정
pub(crate) fn info_for(accounts: &[Account], remote: String, url: String, r: RemoteRepo) -> RemoteInfo {
    let provider = gc_hosting::detect_provider(&r.host, accounts);
    let account = provider.and_then(|p| accounts.iter().find(|a| a.provider == p && a.on_host(&r.host)).cloned());
    RemoteInfo { remote, url, provider, web_url: r.web_url(), repo: r, account }
}

/// `remote.<name>.url` 설정 → (이름, URL, 해석 결과). 해석 불가한 원격은 뺀다.
pub(crate) async fn parsed_remotes(git: &dyn GitBackend, repo: &Path) -> Res<Vec<(String, String, RemoteRepo)>> {
    let out = git.run(repo, &["config", "--get-regexp", r"^remote\..*\.url$"], &[1]).await.map_err(err)?;
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| {
            let (key, url) = l.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name.to_string(), url.to_string(), gc_hosting::parse_remote(url)?))
        })
        .collect())
}

/// 호스트 정규화: 소문자·끝 `/` 제거·`https://` 접두 제거. `http://`·경로·사용자 정보·공백 등은 거절(토큰을 평문·엉뚱한 곳으로 보내지 않는다).
pub(crate) fn norm_host(h: &str) -> Res<String> {
    let t = h.trim();
    if t.len() >= 7 && t[..7].eq_ignore_ascii_case("http://") {
        return Err(gc_i18n::coded!("hosting.insecureHost", "Tokens are only sent over https").json());
    }
    let t = if t.len() >= 8 && t[..8].eq_ignore_ascii_case("https://") { &t[8..] } else { t };
    let t = t.trim_end_matches('/').to_ascii_lowercase();
    let ok = !t.is_empty() && t.len() <= 255 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'));
    if ok { Ok(t) } else { Err(gc_i18n::coded!("hosting.hostMismatch", "The account host does not match the repository host").json()) }
}

/// 저장된 토큰이 있으면 그것, 없으면 `gh`(주입). 빈 문자열은 없는 것으로 본다.
async fn pick_token<F: std::future::Future<Output = Option<String>>>(stored: Option<String>, gh: impl FnOnce() -> F) -> Option<String> {
    match stored.filter(|t| !t.is_empty()) {
        Some(t) => Some(t),
        None => gh().await.filter(|t| !t.is_empty()),
    }
}

/// `gh auth token --hostname <host>`. `path`는 보정된 로그인 셸 PATH. gh가 없거나 로그인 안 했으면 Ok(None),
/// 시간 초과·실행 실패는 Err(토큰 없음으로 뭉개지 않는다).
async fn gh_token(host: &str, path: Option<&str>) -> Res<Option<String>> {
    let host = host.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    let mut cmd = tokio::process::Command::new("gh");
    cmd.args(["auth", "token", "--hostname", host]);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // 다른 계정 작업이 전역 활성 계정을 임시로 바꾸는 중이면, 복원될 원래 계정의 토큰을 명시한다
    if let Some(user) = crate::gh::switched_from(host) {
        cmd.args(["--user", &user]);
    }
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    if let Some(p) = path {
        cmd.env("PATH", p);
    }
    let out = match tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output()).await {
        Err(_) => return Err(gc_i18n::coded!("gh.timeout", "gh timed out").json()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(Err(e)) => return Err(format!("gh: {e}")),
        Ok(Ok(o)) => o,
    };
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|t| !t.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn token_prefers_stored_then_gh() {
        assert_eq!(pick_token(Some("a".into()), || async { Some("g".into()) }).await.as_deref(), Some("a"));
        assert_eq!(pick_token(None, || async { Some("g".into()) }).await.as_deref(), Some("g"));
        assert_eq!(pick_token(Some(String::new()), || async { Some("g".into()) }).await.as_deref(), Some("g"));
        assert_eq!(pick_token(None, || async { None }).await, None);
    }

    fn acct(host: &str) -> Account {
        Account { provider: Provider::GitHub, host: host.into(), username: "me".into() }
    }
    fn rr(host: &str) -> RemoteRepo {
        RemoteRepo { host: host.into(), owner: "o".into(), name: "r".into() }
    }

    #[test]
    fn host_is_normalized_and_http_refused() {
        assert_eq!(norm_host("GitHub.COM/").unwrap(), "github.com");
        assert_eq!(norm_host("HTTPS://Ghe.Example.com:8443//").unwrap(), "ghe.example.com:8443");
        for bad in ["http://github.com", "HTTP://github.com", "", "https://", "github.com/evil", "a@github.com", "github.com?x", "git hub.com", "github.com\\x", "gi\nthub.com"] {
            assert!(norm_host(bad).is_err(), "{bad:?}");
        }
    }

    /// 토큰(저장소 연결·gh)이 다른 호스트로 가지 않는다: 불일치·http는 네트워크·gh·키체인 전에 거절, 대소문자·슬래시 변형은 같은 호스트로 통과
    #[tokio::test]
    async fn pr_auth_binds_token_to_the_repo_host() {
        let dir = std::env::temp_dir().join("gc-pr-auth-test");
        let h = Hosting::new(&dir);
        for (a, r) in [("evil.com", "github.com"), ("github.com.evil.com", "github.com"), ("github.com", "evil.com"), ("api.github.com", "github.com"), ("http://github.com", "github.com"), ("github.com", "http://github.com"), ("https://github.com@evil.com", "github.com"), ("127.0.0.1:1", "github.com")] {
            let e = h.pr_auth(Some(acct(a)), &rr(r), None, Some("bound-token".into())).await.unwrap_err();
            assert!(e.contains("hosting.hostMismatch") || e.contains("hosting.insecureHost"), "{a} vs {r}: {e}");
        }
        for a in ["GitHub.com", "github.com/", "HTTPS://GITHUB.COM"] {
            let (got, tok) = h.pr_auth(Some(acct(a)), &rr("github.com"), None, Some("bound-token".into())).await.unwrap();
            assert_eq!((got.host.as_str(), tok.as_str()), ("github.com", "bound-token"));
        }
    }
}
