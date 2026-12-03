//! PR 쓰기(GitHub REST): 일반 코멘트·리뷰 제출·머지. 값 검증은 전부 여기서(백엔드 강제): UI 검사는 우회되므로 믿지 않는다.
//! 본문은 JSON 필드로만 가므로 `-`로 시작하는 값이 옵션으로 해석될 일이 없다(gh CLI는 쓰지 않는다).
use crate::api::{req, send};
use crate::{Account, Error, Provider, RemoteRepo, Result};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// 머지 방식 허용 목록. 그 밖의 문자열은 역직렬화에서 거절된다.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn id(self) -> &'static str {
        match self {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        }
    }
}

/// 리뷰 이벤트 허용 목록(GitHub 값 그대로).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeResult {
    pub sha: String,
    pub branch_deleted: bool,
    /// 머지는 됐지만 브랜치를 지우지 못했거나 지우지 않은 이유(머지 자체의 성공을 막지 않는다)
    pub branch_note: Option<String>,
}

/// GitHub PR 번호 상한(i32). 0·음수는 u64 역직렬화에서 이미 거절된다.
const MAX_NUMBER: u64 = i32::MAX as u64;
/// GitHub 코멘트·리뷰 본문 상한(문자 수)
const MAX_BODY: usize = 65_536;

fn bad(what: &str) -> Error {
    Error::Rejected(what.to_string())
}

fn check_number(n: u64) -> Result<()> {
    if (1..=MAX_NUMBER).contains(&n) { Ok(()) } else { Err(bad("number")) }
}

/// 경로에 들어가는 owner·name: 영문·숫자·`.`·`_`·`-`만, `.`·`..` 금지(경로 이동·쿼리 주입 방지).
fn check_repo(repo: &RemoteRepo) -> Result<()> {
    let ok = |s: &str| !s.is_empty() && s != "." && s != ".." && s.len() <= 100 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok(&repo.owner) && ok(&repo.name) { Ok(()) } else { Err(bad("repo")) }
}

fn check_body(body: &str, required: bool) -> Result<()> {
    if body.chars().count() > MAX_BODY || body.contains('\0') || (required && body.trim().is_empty()) {
        return Err(bad("body"));
    }
    Ok(())
}

fn github(a: &Account) -> Result<()> {
    if a.provider == Provider::GitHub { Ok(()) } else { Err(Error::UnsupportedProvider) }
}

/// 일반 코멘트: `POST /repos/{o}/{r}/issues/{n}/comments {body}` → 코멘트 웹 URL. 본문 필수.
pub async fn pr_comment(a: &Account, token: &str, repo: &RemoteRepo, number: u64, body: &str) -> Result<String> {
    github(a)?;
    check_number(number)?;
    check_repo(repo)?;
    check_body(body, true)?;
    let b = req(a, token, Method::POST, &format!("/repos/{}/{}/issues/{number}/comments", repo.owner, repo.name)).json(&json!({"body": body}));
    send(b).await?["html_url"].as_str().map(String::from).ok_or(Error::BadResponse)
}

/// 리뷰 제출(줄 코멘트 없음): `POST /repos/{o}/{r}/pulls/{n}/reviews {event, body}` → 리뷰 웹 URL.
/// 변경 요청·코멘트는 본문 필수, 승인은 선택.
pub async fn pr_review(a: &Account, token: &str, repo: &RemoteRepo, number: u64, event: ReviewEvent, body: &str) -> Result<String> {
    github(a)?;
    check_number(number)?;
    check_repo(repo)?;
    check_body(body, event != ReviewEvent::Approve)?;
    let event = match event {
        ReviewEvent::Approve => "APPROVE",
        ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        ReviewEvent::Comment => "COMMENT",
    };
    let b = req(a, token, Method::POST, &format!("/repos/{}/{}/pulls/{number}/reviews", repo.owner, repo.name)).json(&json!({"event": event, "body": body}));
    send(b).await?["html_url"].as_str().map(String::from).ok_or(Error::BadResponse)
}

/// 커밋 id: 40자(sha1) 또는 64자(sha256) 소문자 16진
fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 머지 직전 PR 상태 판정(순수). 열림·미머지·초안 아님·충돌 아님이어야 한다. 반환: (head sha, head 브랜치, 같은 저장소 브랜치인가, 기본 브랜치)
/// `mergeable`이 null이면 GitHub이 아직 계산 중이라 `Ok(None)`.
fn precheck(v: &Value) -> Result<Option<(String, String, bool, String)>> {
    if v["state"] != "open" || v["merged"].as_bool() == Some(true) {
        return Err(bad("pull request is not open"));
    }
    if v["draft"].as_bool() == Some(true) {
        return Err(bad("pull request is a draft"));
    }
    if v["mergeable"].as_bool() == Some(false) || v["mergeable_state"] == "dirty" {
        return Err(bad("pull request has merge conflicts"));
    }
    if v["mergeable"].is_null() {
        return Ok(None);
    }
    let sha = v["head"]["sha"].as_str().filter(|s| is_sha(s)).ok_or(Error::BadResponse)?;
    let head_repo = v["head"]["repo"]["full_name"].as_str();
    let same = head_repo.is_some() && head_repo == v["base"]["repo"]["full_name"].as_str();
    Ok(Some((sha.into(), v["head"]["ref"].as_str().unwrap_or_default().into(), same, v["base"]["repo"]["default_branch"].as_str().unwrap_or_default().into())))
}

/// 지워도 되는 브랜치 이름인가: 비어 있지 않고 `.`·`..`·빈 구성요소가 없다(URL 경로 이동 방지)
fn deletable(branch: &str) -> bool {
    !branch.is_empty() && branch.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

/// 브랜치를 지우지 않는 이유(지워도 되면 None). 기본 브랜치를 모르면(빈 값) 같은 이름일 수 있어 지우지 않는다.
fn keep_branch(same_repo: bool, head_ref: &str, default_branch: &str) -> Option<&'static str> {
    if !same_repo {
        Some("fork branch")
    } else if default_branch.is_empty() {
        Some("default branch unknown")
    } else if head_ref == default_branch || !deletable(head_ref) {
        Some("protected branch name")
    } else {
        None
    }
}

/// 머지: `GET /pulls/{n}`로 상태를 다시 확인(열림·초안 아님·충돌 아님, 계산 중이면 몇 번 기다림) →
/// `PUT /pulls/{n}/merge {merge_method, sha}`(`sha` = 확인한 head, 그 사이 푸시가 있으면 GitHub이 409로 거절) →
/// `expected_head` = 사용자가 화면에서 본 head sha(소문자 16진 40·64자). GET 결과의 head와 다르면 거절(화면을 본 뒤 푸시된 코드를 머지하지 않는다).
/// `delete_branch`면 같은 저장소의 head 브랜치만(포크·기본 브랜치는 지우지 않음) `DELETE /git/refs/heads/{branch}`.
pub async fn pr_merge(a: &Account, token: &str, repo: &RemoteRepo, number: u64, method: MergeMethod, delete_branch: bool, expected_head: &str) -> Result<MergeResult> {
    github(a)?;
    check_number(number)?;
    check_repo(repo)?;
    if !is_sha(expected_head) {
        return Err(bad("expected head sha"));
    }
    let (o, n) = (&repo.owner, &repo.name);
    let mut checked = None;
    for i in 0..4 {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
        let v = send(req(a, token, Method::GET, &format!("/repos/{o}/{n}/pulls/{number}"))).await?;
        if let Some(c) = precheck(&v)? {
            if c.0 != expected_head {
                return Err(bad("pull request head changed; reload and try again"));
            }
            checked = Some(c);
            break;
        }
    }
    let (sha, head_ref, same_repo, default_branch) = checked.ok_or_else(|| bad("mergeability is still being computed; try again"))?;
    let v = send(req(a, token, Method::PUT, &format!("/repos/{o}/{n}/pulls/{number}/merge")).json(&json!({"merge_method": method.id(), "sha": sha}))).await?;
    if v["merged"].as_bool() != Some(true) {
        return Err(bad("not merged"));
    }
    let merged = v["sha"].as_str().unwrap_or_default().to_string();
    let (branch_deleted, branch_note) = if !delete_branch {
        (false, None)
    } else if let Some(why) = keep_branch(same_repo, &head_ref, &default_branch) {
        (false, Some(why.to_string()))
    } else {
        let path = head_ref.split('/').map(|s| urlencoding::encode(s).into_owned()).collect::<Vec<_>>().join("/");
        match send(req(a, token, Method::DELETE, &format!("/repos/{o}/{n}/git/refs/heads/{path}"))).await {
            Ok(_) => (true, None),
            Err(e) => (false, Some(e.to_string())),
        }
    };
    Ok(MergeResult { sha: merged, branch_deleted, branch_note })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::mock;

    fn acct(host: &str) -> Account {
        Account { provider: Provider::GitHub, host: host.into(), username: "me".into() }
    }
    fn repo() -> RemoteRepo {
        RemoteRepo { host: "x".into(), owner: "o".into(), name: "r".into() }
    }
    fn body_of(raw: &str) -> Value {
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    fn pr(extra: Value) -> Value {
        let mut v = json!({"state":"open","merged":false,"draft":false,"mergeable":true,"mergeable_state":"clean",
            "head":{"sha":SHA,"ref":"feat","repo":{"full_name":"o/r"}},"base":{"repo":{"full_name":"o/r","default_branch":"main"}}});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn method_and_event_are_allow_lists() {
        for m in ["merge", "squash", "rebase"] {
            assert!(serde_json::from_value::<MergeMethod>(json!(m)).is_ok());
        }
        for m in ["Merge", "SQUASH", "fast-forward", "--squash", "merge ", "", "merge\n"] {
            assert!(serde_json::from_value::<MergeMethod>(json!(m)).is_err(), "{m}");
        }
        assert!(serde_json::from_value::<ReviewEvent>(json!("REQUEST_CHANGES")).is_ok());
        for e in ["approve", "DISMISS", "PENDING", "--approve", ""] {
            assert!(serde_json::from_value::<ReviewEvent>(json!(e)).is_err(), "{e}");
        }
    }

    #[test]
    fn numbers_and_repos_are_checked() {
        assert!(check_number(1).is_ok() && check_number(MAX_NUMBER).is_ok());
        assert!(check_number(0).is_err() && check_number(MAX_NUMBER + 1).is_err() && check_number(u64::MAX).is_err());
        assert!(serde_json::from_value::<u64>(json!(-1)).is_err());
        for (o, n) in [("..", "r"), ("o", "."), ("o/x", "r"), ("o", "r?x=1"), ("o", "r#"), ("", "r"), ("o", "r%2e"), ("o", "-"), ("o", "a b")] {
            let r = RemoteRepo { host: "x".into(), owner: o.into(), name: n.into() };
            // `-`만 있는 이름은 경로 한 칸이라 안전(옵션 해석 없음)
            assert_eq!(check_repo(&r).is_ok(), (o, n) == ("o", "-"), "{o}/{n}");
        }
        assert!(check_body("", true).is_err() && check_body("  \n", true).is_err() && check_body("", false).is_ok());
        assert!(check_body(&"a".repeat(MAX_BODY + 1), false).is_err() && check_body("a\0b", false).is_err());
    }

    #[test]
    fn precheck_rejects_closed_merged_draft_and_conflicts() {
        assert!(precheck(&pr(json!({}))).unwrap().is_some());
        assert!(precheck(&pr(json!({"mergeable": null}))).unwrap().is_none());
        for x in [json!({"state":"closed"}), json!({"merged":true}), json!({"draft":true}), json!({"mergeable":false}), json!({"mergeable_state":"dirty"})] {
            assert!(matches!(precheck(&pr(x.clone())), Err(Error::Rejected(_))), "{x}");
        }
        assert!(matches!(precheck(&pr(json!({"head":{"sha":"abc","ref":"f"}}))), Err(Error::BadResponse)));
        assert!(deletable("feat/x") && !deletable("") && !deletable("a/../b") && !deletable("a//b") && !deletable(".."));
    }

    #[tokio::test]
    async fn comment_sends_body_as_json_even_if_it_looks_like_an_option() {
        let evil = "--body-file /etc/passwd -R x/y\n\"}\r\n";
        let (host, h) = mock(201, r#"{"html_url":"https://gh/c/1"}"#).await;
        assert_eq!(pr_comment(&acct(&host), "tok", &repo(), 7, evil).await.unwrap(), "https://gh/c/1");
        let raw = h.await.unwrap();
        assert!(raw.starts_with("POST /api/v3/repos/o/r/issues/7/comments "));
        assert_eq!(body_of(&raw), json!({"body": evil}));
        // 검증 실패는 네트워크 전에: 서버를 띄우지 않은 주소라 연결을 시도하면 Network 오류가 난다
        let a = acct("http://127.0.0.1:1");
        for r in [pr_comment(&a, "t", &repo(), 0, "x").await, pr_comment(&a, "t", &repo(), 1, " ").await, pr_comment(&a, "t", &repo(), u64::MAX, "x").await] {
            assert!(matches!(r, Err(Error::Rejected(_))));
        }
        let gl = Account { provider: Provider::GitLab, host: "x".into(), username: String::new() };
        assert!(matches!(pr_comment(&gl, "t", &repo(), 1, "x").await, Err(Error::UnsupportedProvider)));
    }

    #[tokio::test]
    async fn review_requires_body_except_approve() {
        let a = acct("http://127.0.0.1:1");
        assert!(matches!(pr_review(&a, "t", &repo(), 1, ReviewEvent::RequestChanges, "").await, Err(Error::Rejected(_))));
        assert!(matches!(pr_review(&a, "t", &repo(), 1, ReviewEvent::Comment, "  ").await, Err(Error::Rejected(_))));
        let (host, h) = mock(200, r#"{"html_url":"https://gh/r/1"}"#).await;
        pr_review(&acct(&host), "tok", &repo(), 3, ReviewEvent::Approve, "").await.unwrap();
        let raw = h.await.unwrap();
        assert!(raw.starts_with("POST /api/v3/repos/o/r/pulls/3/reviews "));
        assert_eq!(body_of(&raw), json!({"event":"APPROVE","body":""}));
        let (host, h) = mock(200, r#"{"html_url":"https://gh/r/2"}"#).await;
        pr_review(&acct(&host), "tok", &repo(), 3, ReviewEvent::RequestChanges, "-x fix").await.unwrap();
        assert_eq!(body_of(&h.await.unwrap()), json!({"event":"REQUEST_CHANGES","body":"-x fix"}));
    }

    #[tokio::test]
    async fn merge_refuses_bad_state_before_put() {
        // 충돌 PR: GET 한 번만 하고 거절(PUT 서버가 없어도 Rejected)
        let (host, h) = mock(200, &pr(json!({"mergeable": false})).to_string()).await;
        let e = pr_merge(&acct(&host), "tok", &repo(), 5, MergeMethod::Squash, true, SHA).await.unwrap_err();
        assert!(matches!(e, Error::Rejected(m) if m.contains("conflicts")));
        assert!(h.await.unwrap().starts_with("GET /api/v3/repos/o/r/pulls/5 "));
        let (host, _h) = mock(200, &pr(json!({"state": "closed"})).to_string()).await;
        assert!(matches!(pr_merge(&acct(&host), "tok", &repo(), 5, MergeMethod::Merge, false, SHA).await, Err(Error::Rejected(_))));
        let a = acct("http://127.0.0.1:1");
        assert!(matches!(pr_merge(&a, "t", &repo(), 0, MergeMethod::Merge, false, SHA).await, Err(Error::Rejected(_))));
        assert!(matches!(pr_merge(&a, "t", &repo(), 1 << 40, MergeMethod::Merge, false, SHA).await, Err(Error::Rejected(_))));
    }

    /// head 고정: 형식이 틀리면 네트워크 전에, 화면이 본 head와 GET의 head가 다르면 PUT 전에 거절
    #[tokio::test]
    async fn merge_pins_expected_head() {
        let a = acct("http://127.0.0.1:1");
        for bad in ["", "abc", &SHA.to_uppercase(), &SHA[..39], &format!("{SHA}0"), "g123456789abcdef0123456789abcdef01234567", "--force"] {
            assert!(matches!(pr_merge(&a, "t", &repo(), 1, MergeMethod::Merge, false, bad).await, Err(Error::Rejected(m)) if m.contains("expected head")), "{bad}");
        }
        assert!(is_sha(&"a".repeat(64)) && !is_sha(&"a".repeat(41)));
        let other = "fedcba9876543210fedcba9876543210fedcba98";
        let (host, h) = mock(200, &pr(json!({})).to_string()).await;
        let e = pr_merge(&acct(&host), "tok", &repo(), 5, MergeMethod::Merge, false, other).await.unwrap_err();
        assert!(matches!(e, Error::Rejected(m) if m.contains("head changed")));
        assert!(h.await.unwrap().starts_with("GET "));
    }

    #[test]
    fn branch_is_kept_when_unsure() {
        assert_eq!(keep_branch(false, "f", "main"), Some("fork branch"));
        assert_eq!(keep_branch(true, "f", ""), Some("default branch unknown"));
        assert_eq!(keep_branch(true, "main", "main"), Some("protected branch name"));
        assert_eq!(keep_branch(true, "a/../b", "main"), Some("protected branch name"));
        assert_eq!(keep_branch(true, "feat", "main"), None);
    }
}
