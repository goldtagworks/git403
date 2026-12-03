import { memo, useRef, useState } from "react";
import { ask } from "../../shared/api/bridge";
import { api } from "../../shared/api/api";
import { ctx, prBus } from "../../shared/model/ops";
import { toast, toastError } from "../../shared/lib/toast";
import { t, useLocale, type Key } from "../../shared/i18n/i18n";
import { countRender } from "../../shared/lib/profile";
import type { InboxPr, PrDetail, PrMergeMethod, PrReviewEvent, RemoteInfo } from "../../shared/api/types";

// PR 쓰기(코멘트·리뷰·머지): 개요 맨 아래 한 카드. 입력·선택 상태는 전부 이 컴포넌트 안(화면·그래프·사이드바는 다시 그려지지 않는다).
// 동시에 하나만(ref 잠금 — 확인창이 뜨기 전부터), 성공하면 상세·목록을 조용히 새로고침, 저장소가 바뀌었으면 늦은 응답은 새로고침하지 않는다.
const EVENT_KEY: Record<PrReviewEvent, Key> = { COMMENT: "prr.w.ev.comment", APPROVE: "prr.w.ev.approve", REQUEST_CHANGES: "prr.w.ev.changes" };
const METHODS: { v: PrMergeMethod; label: string }[] = [{ v: "merge", label: "Merge" }, { v: "squash", label: "Squash" }, { v: "rebase", label: "Rebase" }]; // git 용어는 번역하지 않는다

export const PrWrite = memo(function PrWrite({ pr, d, target, repo, onDone }: { pr: InboxPr; d: PrDetail; target: Pick<RemoteInfo, "repo" | "account">; repo: string; onDone: () => void }) {
  countRender("PrWrite");
  useLocale();
  const [body, setBody] = useState("");
  const [event, setEvent] = useState<PrReviewEvent>("COMMENT");
  const [method, setMethod] = useState<PrMergeMethod>("merge");
  const [del, setDel] = useState(false);
  const [busy, setBusy] = useState(false);
  const [merged, setMerged] = useState(false);
  const lock = useRef(false);
  const text = body.trim();
  const open = (pr.state ?? "OPEN") === "OPEN" && !merged;
  const events: PrReviewEvent[] = pr.isMine ? ["COMMENT"] : ["COMMENT", "APPROVE", "REQUEST_CHANGES"]; // 내 PR은 GitHub이 승인·변경 요청을 거절한다
  const ev = events.includes(event) ? event : "COMMENT";
  const needBody = ev !== "APPROVE";
  const mergeBlock = pr.draft ? t("prr.w.blockDraft") : d.mergeable === "CONFLICTING" ? t("prr.w.blockConflict") : null;
  const fork = d.crossRepo === true; // 포크 PR의 head 브랜치는 다른 저장소에 있어 지우지 않는다
  const delOn = del && !fork;
  const slug = `${target.repo.owner}/${target.repo.name}`;

  /** 하나씩만: 잠금 → 실행 → 성공이면 (저장소가 그대로일 때만) 새로고침. 실패는 오류 토스트, 입력은 그대로.
   *  게시류(`refresh`)는 실패해도(시간 초과 등 실제로는 게시됐을 수 있음) 타임라인을 조용히 다시 읽어 보이게 한다 */
  const send = async (go: () => Promise<boolean>, refresh = false) => {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    try {
      if (await go() && ctx.repo === repo) (onDone(), prBus.emit());
    } catch (e) {
      toastError(e);
      if (refresh && ctx.repo === repo) onDone();
    } finally {
      lock.current = false;
      setBusy(false);
    }
  };
  const acct = target.account;
  const lr = ctx.repo || undefined;
  const comment = () =>
    text &&
    send(async () => {
      await api.prComment(acct, target.repo, pr.number, text, lr);
      toast(t("prr.w.commentDone"), { kind: "success", detail: `${slug}#${pr.number}` });
      setBody("");
      return true;
    }, true);
  const review = () =>
    (!needBody || text) &&
    send(async () => {
      if (!(await ask(t("prr.w.reviewConfirm", { num: pr.number, kind: t(EVENT_KEY[ev]) }), { title: t("prr.w.review"), kind: "warning" }))) return false;
      await api.prReview(acct, target.repo, pr.number, ev, text, lr);
      toast(t("prr.w.reviewDone"), { kind: "success", detail: `${slug}#${pr.number} · ${t(EVENT_KEY[ev])}` });
      setBody("");
      return true;
    }, true);
  const merge = () =>
    !mergeBlock &&
    send(async () => {
      const label = METHODS.find((m) => m.v === method)!.label;
      const msg = t(!delOn ? "prr.w.mergeConfirm" : d.crossRepo === false ? "prr.w.mergeConfirmDel" : "prr.w.mergeConfirmDelMaybe", { num: pr.number, method: label, head: pr.head });
      if (!(await ask(msg, { title: t("prr.w.merge"), kind: "warning" }))) return false;
      const r = await api.prMerge(acct, target.repo, pr.number, method, delOn, d.headSha, lr);
      setMerged(true);
      toast(t("prr.w.mergeDone"), { kind: r.branchNote ? "warning" : "success", detail: [`${slug}#${pr.number} · ${label}`, r.branchNote].filter(Boolean).join("\n") });
      return true;
    });

  return (
    <div className="prr-card prr-write" aria-label={t("prr.w.ph")} aria-busy={busy}>
      <textarea value={body} onChange={(e) => setBody(e.target.value)} placeholder={t("prr.w.ph")} aria-label={t("prr.w.ph")} rows={3} spellCheck={false} disabled={busy} />
      <div className="prr-write-row">
        <button disabled={busy || !text} onClick={comment}>{t("prr.w.comment")}</button>
        {open && (
          <>
            <span className="prr-write-gap" />
            <select value={ev} onChange={(e) => setEvent(e.target.value as PrReviewEvent)} aria-label={t("prr.w.event")} disabled={busy}>
              {events.map((x) => <option key={x} value={x}>{t(EVENT_KEY[x])}</option>)}
            </select>
            <button className="go" disabled={busy || (needBody && !text)} onClick={review}>{t("prr.w.review")}</button>
          </>
        )}
      </div>
      {open && (
        <div className="prr-write-row prr-merge">
          <select value={method} onChange={(e) => setMethod(e.target.value as PrMergeMethod)} aria-label={t("prr.w.method")} disabled={busy}>
            {METHODS.map((m) => <option key={m.v} value={m.v}>{m.label}</option>)}
          </select>
          <label>
            <input type="checkbox" checked={delOn} onChange={(e) => setDel(e.target.checked)} disabled={busy || fork} />
            {t("prr.w.delBranch")}
          </label>
          {fork && <span className="hint" role="status">{t("prr.w.delFork")}</span>}
          <span className="prr-write-gap" />
          {!mergeBlock && d.mergeable === "UNKNOWN" && <span className="hint" role="status">{t("prr.w.computing")}</span>}
          {mergeBlock && <span className="hint is-warn" role="status">{mergeBlock}</span>}
          <button className="primary" disabled={busy || !!mergeBlock} title={mergeBlock ?? undefined} onClick={merge}>{t("prr.w.merge")}</button>
        </div>
      )}
    </div>
  );
});
