//! IPC 명령 라우팅: 명령 이름 → 인자 파싱 → 담당 모듈 호출 → JSON. 명령 이름·인자 이름(camelCase)·반환 JSON은
//! 예전 Tauri IPC와 같다 (목록은 docs/reuse.md). 본문 로직은 여기 두지 않는다.

use std::path::PathBuf;

use gc_hosting::{Account, Provider, RemoteRepo};
use serde_json::Value;

use crate::util::{blocking, err, json, off, Args, Res};
use crate::{files, graph, open, Backend};

impl Backend {
    /// 명령 하나를 실행한다.
    pub async fn dispatch(&self, cmd: &str, args: Value) -> Res<Value> {
        // AI 차례가 도는 저장소에 대한 쓰기는 여기서 거절한다(repo_gate.rs, docs/security.md)
        #[cfg(feature = "cli")]
        let gate = self.begin_write(cmd, &args).await?; // 쓰기는 작업으로 등록해 요청이 끝날 때까지 들고 있는다(AI 시작의 겹침 확인이 본다)
        let mut a = Args(args);
        let a = &mut a;
        let git = &*self.backend;
        // 모든 명령은 로그인 셸 PATH가 채워진 뒤에 돈다: gh·claude CLI뿐 아니라 git이 부르는 git-lfs 필터·훅도 PATH에서 찾는다
        self.path_ready().await;
        match cmd {
            "set_locale" => {
                gc_i18n::set(&a.get::<String>("locale")?);
                Ok(Value::Null)
            }
            "git_version" => json(git.git_version().await.map_err(|e| e.ipc())?),
            "capabilities" => json(git.capabilities()),
            "initial_repo" => json(&self.initial_repo),
            // ---- 조회 ----
            "load_graph" => {
                let (repo, limit, hidden) = (a.repo()?, a.get::<usize>("limit")?, a.get::<Option<Vec<String>>>("hidden")?.unwrap_or_default());
                json(graph::load_graph(git, &repo, limit, &hidden).await?)
            }
            "load_refs" => json(git.read_refs(&a.repo()?).await.map_err(err)?),
            "load_submodules" => json(git.read_submodules(&a.repo()?).await.map_err(err)?),
            "load_worktrees" => json(git.read_worktrees(&a.repo()?).await.map_err(err)?),
            "lfs_status" => json(git.lfs_status(&a.repo()?).await.map_err(err)?),
            "load_status" => json(git.read_status(&a.repo()?).await.map_err(err)?),
            "changed_files" => {
                let (repo, commit) = (a.repo()?, a.get::<String>("commit")?);
                json(git.changed_files(&repo, &commit).await.map_err(err)?)
            }
            "file_diff" => {
                let (repo, commit, path, eol) = (a.repo()?, a.get::<String>("commit")?, a.get::<String>("path")?, a.get::<bool>("ignoreEol")?);
                let ws = a.get::<Option<bool>>("ignoreWs")?.unwrap_or(false); // 없으면 꺼짐 (VS Code 확장 등 옛 호출)
                json(git.file_diff(&repo, &commit, &path, eol, ws).await.map_err(err)?)
            }
            "file_blob" => {
                let (repo, rev, path) = (a.repo()?, a.get::<Option<String>>("rev")?, a.get::<String>("path")?);
                let bytes = git.file_blob(&repo, rev.as_deref(), &path).await.map_err(err)?;
                json(bytes.as_deref().map(gc_core::base64))
            }
            "worktree_diff" => {
                let (repo, path, staged, untracked, eol) =
                    (a.repo()?, a.get::<String>("path")?, a.get::<bool>("staged")?, a.get::<bool>("untracked")?, a.get::<bool>("ignoreEol")?);
                let ws = a.get::<Option<bool>>("ignoreWs")?.unwrap_or(false);
                json(git.worktree_diff(&repo, &path, staged, untracked, eol, ws).await.map_err(err)?)
            }
            "last_message" => json(git.last_message(&a.repo()?).await.map_err(err)?),
            "commit_message" => {
                let (repo, sha) = (a.repo()?, a.get::<String>("sha")?);
                json(git.commit_message(&repo, &sha).await.map_err(err)?)
            }
            "co_authors" => {
                let (repo, sha) = (a.repo()?, a.get::<String>("sha")?);
                json(git.co_authors(&repo, &sha).await.map_err(err)?)
            }
            "committer" => {
                let (repo, sha) = (a.repo()?, a.get::<String>("sha")?);
                json(git.committer(&repo, &sha).await.map_err(err)?)
            }
            "file_log" => {
                let (repo, path) = (a.repo()?, a.get::<String>("path")?);
                json(git.file_log(&repo, &path, 5000).await.map_err(err)?)
            }
            "compare_refs" => {
                let (repo, ra, rb) = (a.repo()?, a.get::<String>("a")?, a.get::<String>("b")?);
                json(git.compare_refs(&repo, &ra, &rb, 5000).await.map_err(err)?)
            }
            "search_content" => {
                let (repo, text, hidden) = (a.repo()?, a.get::<String>("text")?, a.get::<Option<Vec<String>>>("hidden")?.unwrap_or_default());
                json(git.search_content(&repo, &text, &hidden).await.map_err(err)?)
            }
            "blame" => {
                let (repo, path, rev) = (a.repo()?, a.get::<String>("path")?, a.get::<Option<String>>("rev")?);
                json(git.blame(&repo, &path, rev.as_deref()).await.map_err(err)?)
            }
            // 충돌 파일의 공통 조상·ours·theirs를 바이트로 읽어 UTF-8·NUL 검사(실패하면 오류)하고 작업 파일 지문을 함께 준다.
            "conflict_inputs" => {
                let (repo, path) = (a.repo()?, a.get::<String>("path")?);
                json(git.conflict_blobs(&repo, &path).await.map_err(err)?)
            }
            // 폴더 아래 git 저장소 찾기 (깊이 4). 디스크 순회라 블로킹 스레드에서 돈다.
            "find_repos" => {
                let root: PathBuf = a.get("root")?;
                let repos = tokio::task::spawn_blocking(move || gc_core::find_repos(&root, 4)).await.map_err(|e| e.to_string())?;
                json(repos.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>())
            }
            // 앱 전용 저장소 폴더(`<config_dir>/repos`, 만들어 둠). 폴더 선택기가 없는 백엔드(gix = Android)만 있고, 데스크탑은 null
            "repos_root" => json(self.repos_root().await?),
            // ---- jj 모드 (gc-jj): 켜짐 여부는 `.jj` 존재, git/jj 표시 선택은 UI 저장소별 설정 ----
            "jj_enable" => {
                let repo = a.repo()?;
                off(move || gc_jj::enable(&repo).map_err(|e| e.json())).await?;
                Ok(Value::Null)
            }
            // jj 떼기(30f+): git HEAD를 브랜치로, `refs/jj/*`·`.jj` 삭제. 경고 `Coded` 배열
            // `expect: {opId}`(필수): `jj_disable_check`가 준 op id. 없거나 16진수가 아니면 `jj.badOpId`, 그 사이 jj가 바뀌었으면 `jj.disableChanged`로 거절
            "jj_disable" => {
                let repo = a.repo()?;
                let expect = a.get::<Option<serde_json::Value>>("expect")?.and_then(|v| v.get("opId").and_then(|o| o.as_str()).map(String::from)).unwrap_or_default();
                json(off(move || gc_jj::disable(&repo, &expect).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            // jj 떼기 전 확인(읽기 전용): 보존될 jj 커밋·`@` 설명·머지·다른 작업 공간 수
            "jj_disable_check" => {
                let repo = a.repo()?;
                json(off(move || gc_jj::disable_check(&repo).map_err(|e| e.json())).await?)
            }
            "jj_status" => {
                let repo = a.repo()?;
                json(off(move || gc_jj::status(&repo).map_err(|e| e.json())).await?)
            }
            // jj 쓰기 작업(30e): 모두 블로킹 스레드(저장소별 직렬화는 gc_jj 안), 성공하면 경고 `Coded` 값 배열(보통 빈 배열), 오류는 `jj.*` 코드 JSON. SHA는 16진수 40자, paths는 저장소 상대 파일만
            "jj_new" => {
                let (repo, parents) = (a.repo()?, a.get::<Vec<String>>("parents")?);
                json(off(move || gc_jj::new_commit(&repo, &parents).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_describe" => {
                let (repo, sha, message) = (a.repo()?, a.get::<String>("sha")?, a.get::<String>("message")?);
                json(off(move || gc_jj::describe(&repo, &sha, &message).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_edit" => {
                let (repo, sha) = (a.repo()?, a.get::<String>("sha")?);
                json(off(move || gc_jj::edit(&repo, &sha).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_squash" => {
                let (repo, sha, paths) = (a.repo()?, a.get::<Option<String>>("sha")?, a.get::<Option<Vec<String>>>("paths")?.unwrap_or_default());
                json(off(move || gc_jj::squash(&repo, sha.as_deref(), &paths).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_split" => {
                let (repo, sha, paths) = (a.repo()?, a.get::<String>("sha")?, a.get::<Vec<String>>("paths")?);
                json(off(move || gc_jj::split(&repo, &sha, &paths).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_abandon" => {
                let (repo, sha) = (a.repo()?, a.get::<String>("sha")?);
                json(off(move || gc_jj::abandon(&repo, &sha).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            // jj 30f: operation log·undo·restore·북마크. 쓰기는 위와 같은 execute 흐름(경고 배열 반환), 조회는 읽기 전용
            "jj_op_log" => {
                let (repo, limit) = (a.repo()?, a.get::<Option<usize>>("limit")?);
                json(off(move || gc_jj::op_log(&repo, limit).map_err(|e| e.json())).await?)
            }
            "jj_undo" => {
                let repo = a.repo()?;
                json(off(move || gc_jj::undo(&repo).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_op_restore" => {
                let (repo, op_id) = (a.repo()?, a.get::<String>("opId")?);
                json(off(move || gc_jj::op_restore(&repo, &op_id).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_bookmarks" => {
                let repo = a.repo()?;
                json(off(move || gc_jj::bookmarks(&repo).map_err(|e| e.json())).await?)
            }
            "jj_bookmark_set" => {
                let (repo, name, sha, back) = (a.repo()?, a.get::<String>("name")?, a.get::<String>("sha")?, a.get::<Option<bool>>("allowBackwards")?.unwrap_or(false));
                json(off(move || gc_jj::bookmark_set(&repo, &name, &sha, back).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_bookmark_delete" => {
                let (repo, name) = (a.repo()?, a.get::<String>("name")?);
                json(off(move || gc_jj::bookmark_delete(&repo, &name).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            "jj_bookmark_track" => {
                let (repo, name, remote) = (a.repo()?, a.get::<String>("name")?, a.get::<String>("remote")?);
                json(off(move || gc_jj::bookmark_track(&repo, &name, &remote).map(|w| w.iter().map(gc_i18n::Coded::value).collect::<Vec<_>>()).map_err(|e| e.json())).await?)
            }
            // ---- 통계 ----
            "repo_stats" => {
                let (repo, range, branch, with_lines, token) =
                    (a.repo()?, a.get::<gc_core::StatsRange>("range")?, a.get::<Option<String>>("branch")?, a.get::<bool>("withLines")?, a.get::<String>("token")?);
                json(self.stats.run(git, repo, range, branch, with_lines, token).await?)
            }
            "cancel_stats" => {
                self.stats.cancel(&a.get::<String>("token")?);
                Ok(Value::Null)
            }
            // ---- 감시 ----
            "watch_repo" => {
                let emit = self.emit.clone();
                self.watch.watch(a.repo()?, move |c| emit.emit("repo-changed", serde_json::to_value(c).unwrap_or(Value::Null))).await?;
                Ok(Value::Null)
            }
            "watch_add" => {
                let emit = self.emit.clone();
                self.watch.add(a.repo()?, move |c| emit.emit("repo-changed", serde_json::to_value(c).unwrap_or(Value::Null))).await?;
                Ok(Value::Null)
            }
            "watch_remove" => {
                self.watch.remove(&a.repo()?);
                Ok(Value::Null)
            }
            // ---- 변경·커밋 ----
            "stage" => {
                let (repo, paths) = (a.repo()?, a.get::<Vec<String>>("paths")?);
                json(git.stage(&repo, &paths).await.map_err(err)?)
            }
            "unstage" => {
                let (repo, paths) = (a.repo()?, a.get::<Vec<String>>("paths")?);
                json(git.unstage(&repo, &paths).await.map_err(err)?)
            }
            "discard" => {
                let (repo, tracked, untracked) = (a.repo()?, a.get::<Vec<String>>("tracked")?, a.get::<Vec<String>>("untracked")?);
                json(git.discard(&repo, &tracked, &untracked).await.map_err(err)?)
            }
            "trash_files" => {
                let (repo, paths) = (a.repo()?, a.get::<Vec<String>>("paths")?);
                json(blocking(move || gc_core::trash_files(&repo, &paths)).await?)
            }
            "restore_file" => {
                let (repo, rev, paths) = (a.repo()?, a.get::<String>("rev")?, a.get::<Vec<String>>("paths")?);
                json(git.restore_file(&repo, &rev, &paths).await.map_err(err)?)
            }
            // hunk(또는 그 안의 일부 줄) 단위 스테이지·언스테이지·버리기. target: "stage" | "unstage" | "discard"
            "apply_partial" => {
                let (repo, diff, hunk, lines, target) =
                    (a.repo()?, a.get::<String>("diff")?, a.get::<usize>("hunk")?, a.get::<Option<Vec<usize>>>("lines")?, a.get::<String>("target")?);
                let target = match target.as_str() {
                    "stage" => gc_core::PatchTarget::Stage,
                    "unstage" => gc_core::PatchTarget::Unstage,
                    _ => gc_core::PatchTarget::Discard,
                };
                json(git.apply_partial(&repo, &diff, hunk, lines.as_deref(), target).await.map_err(err)?)
            }
            "commit" => {
                let (repo, message, amend) = (a.repo()?, a.get::<String>("message")?, a.get::<bool>("amend")?);
                json(git.commit(&repo, &message, amend).await.map_err(err)?)
            }
            "rebase_interactive" => {
                let (repo, base, steps) = (a.repo()?, a.get::<String>("base")?, a.get::<Vec<gc_core::RebaseStep>>("steps")?);
                json(git.rebase_interactive(&repo, &base, &steps).await.map_err(err)?)
            }
            // 루트 `.gitattributes`에 줄바꿈 규칙(`text`/`eol=`)이 있는지
            "eol_rule_exists" => {
                let repo = a.repo()?;
                json(off(move || Ok(gc_core::root_has_eol_rule(&repo))).await?)
            }
            // 스테이지된 파일 중 인덱스에 CRLF가 든 텍스트 파일 (`eol=crlf` 명시 파일 제외)
            "staged_crlf" => json(git.staged_crlf(&a.repo()?).await.map_err(err)?),
            // 스테이지된 내용을 LF로 바꿔 다시 스테이지 (작업 파일은 인덱스와 같을 때만 LF로)
            "fix_crlf" => {
                let (repo, paths) = (a.repo()?, a.get::<Vec<String>>("paths")?);
                json(git.fix_crlf(&repo, &paths).await.map_err(err)?)
            }
            // 결과만 필요한 짧은 git 명령 (checkout, branch -d, tag …). 긴 작업은 start_job.
            // ok: 실패로 보지 않을 종료 코드(예: `config --get` 키 없음 = 1). 생략하면 0만 성공
            "git" => {
                let (repo, args, ok) = (a.repo()?, a.get::<Vec<String>>("args")?, a.get::<Option<Vec<i32>>>("ok")?.unwrap_or_default());
                let argv: Vec<&str> = args.iter().map(String::as_str).collect();
                // 읽기 명령(repo_gate::git_writes)은 `--no-optional-locks`와 같게 돈다: status·diff·describe가 index.lock을 잡지 않는다
                #[cfg(feature = "cli")]
                let read = !gate.git_writes.unwrap_or_else(|| crate::repo_gate::git_writes(&args));
                #[cfg(not(feature = "cli"))]
                let read = false;
                let out = if read { git.run_query(&repo, &argv, &ok).await } else { git.run(&repo, &argv, &ok).await }.map_err(err)?;
                json(String::from_utf8_lossy(&out))
            }
            // ---- 파일 ----
            "append_line" => {
                let (repo, file, line) = (a.repo()?, a.get::<String>("file")?, a.get::<String>("line")?);
                json(off(move || files::append_line(&repo, &file, &line)).await?)
            }
            // 패치 파일이 메일 형식(format-patch)인지. true면 `am`, 아니면 `apply`로 적용한다.
            "patch_is_mail" => {
                let path: PathBuf = a.get("path")?;
                json(blocking(move || gc_core::is_mailbox_patch(&path)).await?)
            }
            "remove_git_dir" => {
                let (repo, path) = (a.repo()?, a.get::<PathBuf>("path")?);
                json(off(move || files::remove_git_dir(&repo, &path)).await?)
            }
            // 저장소 안의 이미 있는 파일을 덮어쓴다 (충돌 도우미 "적용"). `expected`를 주면 그사이 작업 파일이 바뀌지 않았을 때만.
            "write_in_repo" => {
                let (repo, path, text, expected) = (a.repo()?, a.get::<String>("path")?, a.get::<String>("text")?, a.get::<Option<String>>("expected")?);
                json(blocking(move || gc_core::write_in_repo(&repo, &path, &text, expected.as_deref())).await?)
            }
            // ---- 설정 창: 홈·ignore 파일·SSH 키 (docs/reuse.md 설정 절) ----
            "home_dir" => json(gc_core::home_dir().map(|p| p.to_string_lossy().into_owned()).map_err(err)?),
            // 저장소 루트 `.gitignore` 내용 (없으면 빈 문자열)
            "ignore_read" => {
                let repo = a.repo()?;
                json(blocking(move || gc_core::read_text(&gc_core::ignore_path(&repo)?)).await?)
            }
            "ignore_write" => {
                let (repo, text) = (a.repo()?, a.get::<String>("text")?);
                json(blocking(move || gc_core::write_text(&gc_core::ignore_path(&repo)?, &text)).await?)
            }
            "global_ignore_read" => json(files::global_ignore_read(git, a.get("path")?).await?),
            "global_ignore_write" => json(files::global_ignore_write(git, a.get("path")?, a.get("text")?).await?),
            // `~/.gitignore_global`이 없으면 빈 파일로 만들고 경로를 돌려준다
            "global_ignore_ensure" => {
                json(blocking(|| gc_core::ensure_global_ignore(&gc_core::home_dir()?).map(|p| p.to_string_lossy().into_owned())).await?)
            }
            #[cfg(feature = "cli")]
            "ssh_keys" => {
                let dir = gc_core::home_dir().map_err(err)?.join(".ssh");
                json(gc_core::list_keys(&dir).await.map_err(err)?)
            }
            // `~/.ssh/<name>`에 새 ed25519 키. 같은 이름 파일이 있으면 거부.
            #[cfg(feature = "cli")]
            "ssh_generate" => {
                let (name, passphrase, comment) = (a.get::<String>("name")?, a.get::<String>("passphrase")?, a.get::<String>("comment")?);
                let dir = gc_core::home_dir().map_err(err)?.join(".ssh");
                json(gc_core::generate_key(&dir, &name, &passphrase, &comment).await.map_err(err)?)
            }
            // ssh-keygen을 쓰는 키 관리는 프로세스를 띄우므로 순수 Rust 백엔드(`cli` 없음)에서는 미지원
            #[cfg(not(feature = "cli"))]
            "ssh_keys" | "ssh_generate" => Err(gc_core::Error::Unsupported("ssh".into()).ipc()),
            // ---- 호스팅 계정 · PR ----
            "accounts_list" => {
                let accts = self.hosting.accounts();
                json(off(move || accts.list().map_err(|e| e.ipc())).await?)
            }
            // 토큰을 서비스에 확인한 뒤 키체인에 저장. host가 비면 기본 호스트. Bitbucket 토큰은 `사용자명:앱 비밀번호`.
            "account_add" => {
                let (provider, host, token) = (a.get::<Provider>("provider")?, a.get::<String>("host")?, a.get::<String>("token")?);
                json(self.hosting.accounts().add(provider, &host, &token).await.map_err(|e| e.ipc())?)
            }
            "account_remove" => {
                let account: Account = a.get("account")?;
                let accts = self.hosting.accounts();
                json(off(move || accts.remove(&account).map_err(|e| e.ipc())).await?)
            }
            "remote_info" => json(self.hosting.remote_info(git, &a.repo()?).await?),
            "author_avatars" => {
                let (repo, items) = (a.repo()?, a.get::<Vec<gc_hosting::AvatarQuery>>("items")?);
                let r = repo.clone();
                json(self.hosting.author_avatars(git, self.path_env(), &repo, items, |remote| async move { self.gh_read_token(&r, &remote).await }).await?)
            }
            "pr_create" => {
                let (account, repo, head, base, title, body, draft) = (
                    a.get::<Account>("account")?,
                    a.get::<RemoteRepo>("repo")?,
                    a.get::<String>("head")?,
                    a.get::<String>("base")?,
                    a.get::<String>("title")?,
                    a.get::<String>("body")?,
                    a.get::<bool>("draft")?,
                );
                let local = a.get::<Option<PathBuf>>("localRepo")?;
                let token = match self.gh_bound_token(local.as_deref(), &repo).await? {
                    Some(t) => t,
                    None => self.hosting.token(&account).await?,
                };
                json(gc_hosting::create_pr(&account, &token, &repo, &head, &base, &title, &body, draft).await.map_err(|e| e.ipc())?)
            }
            "pr_list" => {
                let (account, repo) = (a.get::<Account>("account")?, a.get::<RemoteRepo>("repo")?);
                let local = a.get::<Option<PathBuf>>("localRepo")?;
                let token = match self.gh_bound_token(local.as_deref(), &repo).await? {
                    Some(t) => t,
                    None => self.hosting.token(&account).await?,
                };
                json(gc_hosting::list_prs(&account, &token, &repo).await.map_err(|e| e.ipc())?)
            }
            // PR 리뷰(GitHub GraphQL). account 생략 가능(그러면 `gh auth token`)
            "pr_inbox" => {
                let (account, repo, me) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<Option<String>>("me")?);
                // state: "open"(기본)|"closed"(닫힘·머지됨 50개)
                let closed = match a.get::<Option<String>>("state")?.as_deref() {
                    None | Some("open") => false,
                    Some("closed") => true,
                    Some(o) => return Err(format!("invalid argument `state`: {o}")),
                };
                // activity: 최근 활동(타임라인)도 받을지. 생략 = 받음. 끄면 응답이 훨씬 빠르다
                let activity = a.get::<Option<bool>>("activity")?.unwrap_or(true);
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_inbox(account, &repo, me, closed, activity, self.path_env(), bound).await?)
            }
            "pr_detail" => {
                let (account, repo, number) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<u64>("number")?);
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_detail(account, &repo, number, self.path_env(), bound).await?)
            }
            // PR 리뷰 게시: event = COMMENT|APPROVE|REQUEST_CHANGES, comments[{path,line,startLine?,side?,body}] → 리뷰 URL
            "pr_review_submit" => {
                let (account, repo, number) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<u64>("number")?);
                let (commit_id, event, body) = (a.get::<String>("commitId")?, a.get::<String>("event")?, a.get::<String>("body")?);
                let comments = a.get::<Vec<gc_hosting::ReviewComment>>("comments")?;
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_review_submit(account, &repo, number, &commit_id, &event, &body, &comments, self.path_env(), bound).await?)
            }
            // PR 쓰기(GitHub REST, 값 검증은 gc_hosting::pr_write): 일반 코멘트 → URL
            "pr_comment" => {
                let (account, repo, number, body) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<u64>("number")?, a.get::<String>("body")?);
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_comment(account, &repo, number, &body, self.path_env(), bound).await?)
            }
            // event = APPROVE|REQUEST_CHANGES|COMMENT → 리뷰 URL
            "pr_review" => {
                let (account, repo, number) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<u64>("number")?);
                let (event, body) = (a.get::<gc_hosting::ReviewEvent>("event")?, a.get::<String>("body")?);
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_review(account, &repo, number, event, &body, self.path_env(), bound).await?)
            }
            // method = merge|squash|rebase, deleteBranch 생략 = false, expectedHeadSha = 화면이 본 head(필수, 소문자 16진 40·64자) → {sha, branchDeleted, branchNote}
            "pr_merge" => {
                let (account, repo, number) = (a.get::<Option<Account>>("account")?, a.get::<RemoteRepo>("repo")?, a.get::<u64>("number")?);
                let method = a.get::<gc_hosting::MergeMethod>("method")?;
                let delete_branch = a.get::<Option<bool>>("deleteBranch")?.unwrap_or(false);
                let expected_head = a.get::<String>("expectedHeadSha")?;
                let bound = self.gh_bound_token(a.get::<Option<PathBuf>>("localRepo")?.as_deref(), &repo).await?;
                json(self.hosting.pr_merge(account, &repo, number, method, delete_branch, &expected_head, self.path_env(), bound).await?)
            }
            // ---- gh(GitHub CLI) 계정: 표시·전환·저장소 연결 (docs/reuse.md gh 절) ----
            "gh_accounts" => json(self.gh_accounts(a.get::<Option<String>>("host")?).await?),
            "gh_switch" => {
                let (host, user) = (a.get::<String>("host")?, a.get::<String>("user")?);
                self.gh_switch(&host, &user).await?;
                Ok(Value::Null)
            }
            "gh_repo_account" => json(self.gh_repo_account(&a.repo()?).await?),
            // user 생략·빈 값 = 연결 해제
            "gh_bind" => {
                let (repo, user) = (a.repo()?, a.get::<Option<String>>("user")?);
                self.gh_bind(&repo, user).await?;
                Ok(Value::Null)
            }
            "gh_probe" => json(self.gh_probe(&a.repo()?).await?),
            // 토큰 없이 브라우저로 PR을 만드는 페이지 / 커밋 페이지 URL
            "pr_web_url" => {
                let (provider, repo, head, base) = (a.get::<Provider>("provider")?, a.get::<RemoteRepo>("repo")?, a.get::<String>("head")?, a.get::<String>("base")?);
                json(gc_hosting::pr_web_url(provider, &repo, &head, &base))
            }
            "commit_web_url" => {
                let (provider, repo, sha) = (a.get::<Provider>("provider")?, a.get::<RemoteRepo>("repo")?, a.get::<String>("sha")?);
                json(gc_hosting::commit_web_url(provider, &repo, &sha))
            }
            // ---- 설정 내보내기·가져오기 (docs/reuse.md settings_io) ----
            "settings_export" => json(self.settings_export(a.get("ui")?).await?),
            "settings_export_file" => json(self.settings_export_file(a.get("ui")?, a.get("path")?).await?),
            "settings_read_file" => json(self.settings_read_file(a.get("path")?).await?),
            "settings_import_preview" => json(self.settings_import_preview(a.get("json")?, a.get("ui")?).await?),
            "settings_import_apply" => json(self.settings_import_apply(a.get("json")?, a.get("sections")?, a.get("ui")?).await?),
            // ---- AI ----
            // 쓸 방식이 없으면 `active`가 None이고 UI가 AI 메뉴를 숨긴다.
            "ai_status" => json(self.ai.status(self.path_env()).await?),
            "ai_settings_set" => {
                // provider 생략 = 선택된 공급자의 설정. select: true면 그 공급자를 선택
                let (provider, model, method, consent) = (a.get("provider")?, a.get("model")?, a.get("method")?, a.get("consent")?);
                let select = a.get::<Option<bool>>("select")?.unwrap_or(false);
                // conventions: 커밋·PR에 저장소 규칙을 붙일지(공급자와 무관한 전역 설정)
                let conventions = a.get("conventions")?;
                json(self.ai.set_settings(provider, model, method, consent, select, conventions).await?)
            }
            "ai_key_set" => {
                let key: String = a.get("key")?;
                let p = self.ai.key_provider(a.get("provider")?).await?;
                json(off(move || gc_ai::key_set(&gc_hosting::Keychain, p, &key).map_err(|e| e.ipc())).await?)
            }
            "ai_key_delete" => {
                let p = self.ai.key_provider(a.get("provider")?).await?;
                json(off(move || gc_ai::key_delete(&gc_hosting::Keychain, p).map_err(|e| e.ipc())).await?)
            }
            "ai_run" => {
                let (task, parts, token) = (a.get::<gc_ai::Task>("task")?, a.get::<Vec<gc_ai::Part>>("parts")?, a.get::<String>("token")?);
                // 선택: 이번 호출만 모델·노력(low|medium|high) 덮어쓰기. 생략하면 설정 그대로
                let opts = gc_ai::Opts { model: a.get("model")?, effort: a.get("effort")? };
                // 선택: repo(저장소 경로) — 있으면 커밋·PR 작업에 그 저장소의 규칙을 붙인다
                let repo = a.get::<Option<PathBuf>>("repo")?;
                self.ai.run(self.backend.clone(), self.path_env().map(String::from), repo, task, parts, token, opts).await
            }
            "ai_cancel" => {
                self.ai.cancel(a.get("token")?);
                Ok(Value::Null)
            }
            // ---- AI 채팅 (이벤트 `ai-chat`) ----
            #[cfg(feature = "cli")]
            "ai_chat_start" => {
                let (repo, conversation, input, session) = (a.repo()?, a.get::<String>("conversation")?, a.get::<String>("input")?, a.get::<Option<String>>("sessionId")?);
                // confirmed: 사용자가 위험 확인창(공개·다수 협업자·판정 불가)에서 승낙했는지. 필요한데 false면 `aiChat.confirmRequired`
                // seen: 확인창에서 본 `{fingerprint, configFp}`(`ai_chat_risk` 응답). 다시 판정한 값과 같을 때만 확인으로 인정한다
                let confirmed = a.get::<Option<bool>>("confirmed")?.unwrap_or(false);
                let seen = a.get::<Option<serde_json::Value>>("seen")?.and_then(|v| Some(crate::ai_chat::Seen { fingerprint: v.get("fingerprint")?.as_str()?.to_owned(), config_fp: v.get("configFp")?.as_str()?.to_owned() }));
                let confirmed = if confirmed { seen } else { None };
                self.ai_chat_start(gc_ai::Provider::Anthropic.program(), repo, conversation, input, session, confirmed).await
            }
            #[cfg(feature = "cli")]
            "ai_chat_risk" => self.ai_chat_risk_ipc(a.repo()?).await,
            #[cfg(feature = "cli")]
            "ai_chat_cancel" => {
                self.ai_chat_cancel(&a.get::<String>("conversation")?);
                Ok(Value::Null)
            }
            #[cfg(feature = "cli")]
            "ai_backup_restore" => {
                let (repo, id, branch) = (a.repo()?, a.get::<String>("id")?, a.get::<Option<String>>("branch")?);
                // branches: 백업 때의 다른 로컬 브랜치 위치도 되돌림, wip: 백업 때의 작업 트리 스냅숏 내용도 되돌림(둘 다 사용자 확인 뒤에만)
                let (abort, branches, wip) = (a.get::<Option<bool>>("abortOngoing")?.unwrap_or(false), a.get::<Option<bool>>("branches")?.unwrap_or(false), a.get::<Option<bool>>("wip")?.unwrap_or(false));
                let digest = a.get::<Option<String>>("digest")?; // 백업 때의 지문(이력의 `backup.digest`) — 있으면 백업 ref가 그대로인지 확인
                self.ai_backup_restore(repo, id, branch, abort, branches, wip, digest).await
            }
            #[cfg(feature = "cli")]
            "ai_history_list" => self.ai_history_list(a.repo()?).await,
            #[cfg(feature = "cli")]
            "ai_history_read" => {
                let (repo, conversation) = (a.repo()?, a.get::<String>("conversation")?);
                self.ai_history_read(repo, conversation).await
            }
            #[cfg(feature = "cli")]
            "ai_history_clear" => self.ai_history_clear(a.repo()?).await,
            #[cfg(feature = "cli")]
            "ai_history_prune" => self.ai_history_prune().await,
            #[cfg(feature = "cli")]
            "ai_chat_settings" => self.ai_chat_settings().await,
            #[cfg(feature = "cli")]
            "ai_chat_settings_set" => {
                let (save, days) = (a.get::<Option<bool>>("save")?, a.get::<Option<u32>>("retentionDays")?);
                self.ai_chat_settings_set(save, days).await
            }
            // ---- 외부 앱 ----
            "open_in" => {
                let (repo, what, app, path) = (a.repo()?, a.get::<String>("what")?, a.get::<Option<String>>("app")?, a.get::<Option<String>>("path")?);
                open::open_in(self.path_env(), repo, what, app, path).await?;
                Ok(Value::Null)
            }
            // ---- 긴 작업 ----
            "run_detached" => {
                let (repo, args, token) = (a.repo()?, a.get::<Vec<String>>("args")?, a.get::<String>("token")?);
                self.run_detached(repo, args, token).await?;
                Ok(Value::Null)
            }
            "cancel_detached" => {
                self.jobs.cancel_detached(&a.get::<String>("token")?);
                Ok(Value::Null)
            }
            "start_job" => {
                let (repo, args, interactive) = (a.repo()?, a.get::<Vec<String>>("args")?, a.get::<Option<bool>>("interactive")?);
                // ghRestore: 연결된 gh 계정으로 임시 전환했다면 끝난 뒤 원래 계정으로 되돌릴지(생략 = true)
                let restore = a.get::<Option<bool>>("ghRestore")?.unwrap_or(true);
                // ghUser: clone에 쓸 gh 계정(URL host에 로그인된 계정, https만)
                let gh_user = a.get::<Option<String>>("ghUser")?;
                json(self.start_job(repo, args, interactive, gh_user, restore).await?)
            }
            "start_shell" => {
                let (repo, command) = (a.repo()?, a.get::<String>("command")?);
                json(self.start_shell(repo, command).await?)
            }
            "cancel_job" => {
                self.jobs.cancel(a.get("job")?);
                Ok(Value::Null)
            }
            // 저장소를 열 때 부른다. 바로 돌아오고 commit-graph는 백그라운드로 만든다.
            "ensure_commit_graph" => {
                crate::jobs::spawn_commit_graph(self.clone(), a.repo()?);
                Ok(Value::Null)
            }
            // 남은 `.lock` 파일 복구(feature `cli`, stale_lock.rs): check는 읽기(지워도 되는지만 확인), remove는 같은 검증을 다시 거쳐 지운다
            #[cfg(feature = "cli")]
            "stale_lock_check" => {
                let (repo, path) = (a.repo()?, a.get::<String>("path")?);
                self.stale_lock_check(repo, path).await
            }
            #[cfg(feature = "cli")]
            "stale_lock_remove" => {
                let (repo, path) = (a.repo()?, a.get::<String>("path")?);
                self.stale_lock_remove(repo, path, gate.reg.as_ref().map(crate::jobs::JobReg::id)).await
            }
            "askpass_reply" => {
                let (id, answer) = (a.get::<u64>("id")?, a.get::<Option<String>>("answer")?);
                self.askpass.reply(id, answer);
                Ok(Value::Null)
            }
            _ => Err(format!("unknown command: {cmd}")),
        }
    }
}
