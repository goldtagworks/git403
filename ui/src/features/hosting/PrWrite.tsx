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

  /** 하나씩만: 잠금 → 실행 → 성공이면 (저장소가 그대로일 때만) 새로고침. 실패는 오류 토스트, 입력은 그대로 */
  const send = async (go: () => Promise<boolean>) => {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    try {
      if (await go() && ctx.repo === repo) (onDone(), prBus.emit());
    } catch (e) {
      toastError(e);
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
      toast(t("prr.w.commentDone"), { kind: "success", detail: `#${pr.number}` });
      setBody("");
      return true;
    });
  const review = () =>
    (!needBody || text) &&
    send(async () => {
      if (!(await ask(t("prr.w.reviewConfirm", { num: pr.number, kind: t(EVENT_KEY[ev]) }), { title: t("prr.w.review"), kind: "warning" }))) return false;
      await api.prReview(acct, target.repo, pr.number, ev, text, lr);
      toast(t("prr.w.reviewDone"), { kind: "success", detail: `#${pr.number} · ${t(EVENT_KEY[ev])}` });
      setBody("");
      return true;
    });
  const merge = () =>
    !mergeBlock &&
    send(async () => {
      const label = METHODS.find((m) => m.v === method)!.label;
      const msg = t(del ? "prr.w.mergeConfirmDel" : "prr.w.mergeConfirm", { num: pr.number, method: label, head: pr.head });
      if (!(await ask(msg, { title: t("prr.w.merge"), kind: "warning" }))) return false;
      const r = await api.prMerge(acct, target.repo, pr.number, method, del, lr);
      setMerged(true);
      toast(t("prr.w.mergeDone"), { kind: r.branchNote ? "warning" : "success", detail: [`#${pr.number} · ${label}`, r.branchNote].filter(Boolean).join("\n") });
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
            <input type="checkbox" checked={del} onChange={(e) => setDel(e.target.checked)} disabled={busy} />
            {t("prr.w.delBranch")}
          </label>
          <span className="prr-write-gap" />
          {mergeBlock && <span className="hint is-warn" role="status">{mergeBlock}</span>}
          <button className="primary" disabled={busy || !!mergeBlock} title={mergeBlock ?? undefined} onClick={merge}>{t("prr.w.merge")}</button>
        </div>
      )}
    </div>
  );
});
