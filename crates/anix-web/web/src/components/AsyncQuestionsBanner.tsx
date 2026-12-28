import { useEffect, useState } from 'react';
import { ChevronLeft, ChevronRight, HelpCircle, ShieldAlert } from 'lucide-react';
import { clampQueueIndex, stepQueueIndex } from '../lib/approvalTransport';
import { useI18n } from '../lib/i18n';
import type { AsyncQuestionDto, BotRequestDto } from '../types';
import { PromptCard, renderInlineCodeText } from './PromptCard';

interface AsyncQuestionsBannerProps {
  questions: AsyncQuestionDto[];
  botRequests?: BotRequestDto[];
  onRespondQuestion: (
    q: AsyncQuestionDto,
    decision: 'answer' | 'cancel',
    answer?: string,
  ) => Promise<boolean | void>;
  onRespondBotRequest?: (
    req: BotRequestDto,
    decision: 'answer' | 'approve' | 'reject' | 'cancel',
    answer?: string,
  ) => Promise<boolean | void>;
}

type QueueEntry =
  | { kind: 'question'; q: AsyncQuestionDto }
  | { kind: 'bot_req'; req: BotRequestDto };

/**
 * Persistent non-blocking `ask_user` & Bot `ask`/`propose` cards pinned above the composer.
 * Uses a single-card queue view (matching `ApprovalBanner` and `ElicitationBanner`) with a
 * compact `< 1 / N >` pager whenever multiple requests are pending, so concurrent cards never
 * crowd out the chat timeline or composer on mobile or desktop.
 */
export function AsyncQuestionsBanner({
  questions,
  botRequests = [],
  onRespondQuestion,
  onRespondBotRequest,
}: AsyncQuestionsBannerProps) {
  const { t } = useI18n();
  const [selectedChoices, setSelectedChoices] = useState<Record<string, string>>({});
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [busyId, setBusyId] = useState<string | null>(null);
  const [activeIndex, setActiveIndex] = useState(0);

  const pendingQuestions = questions.filter((q) => q.status === 'pending');
  const pendingBotReqs = botRequests.filter((r) => r.status === 'pending');
  const queue: QueueEntry[] = [
    ...pendingQuestions.map((q) => ({ kind: 'question' as const, q })),
    ...pendingBotReqs.map((req) => ({ kind: 'bot_req' as const, req })),
  ];
  const total = queue.length;
  const effectiveIndex = clampQueueIndex(activeIndex, total);

  useEffect(() => {
    if (activeIndex !== effectiveIndex) {
      setActiveIndex(effectiveIndex);
    }
  }, [activeIndex, effectiveIndex]);

  if (total === 0) return null;

  const current = queue[effectiveIndex];

  const clearEntry = (id: string) => {
    setDrafts((prev) => {
      if (!(id in prev)) return prev;
      const next = { ...prev };
      delete next[id];
      return next;
    });
    setSelectedChoices((prev) => {
      if (!(id in prev)) return prev;
      const next = { ...prev };
      delete next[id];
      return next;
    });
  };

  const effectiveAnswerFor = (id: string, choices?: string[]) => {
    const typed = (drafts[id] ?? '').trim();
    if (typed) return typed;
    if (selectedChoices[id]) return selectedChoices[id];
    if (choices && choices.length > 0) return choices[0];
    return '';
  };

  const submitQuestion = async (
    q: AsyncQuestionDto,
    decision: 'answer' | 'cancel',
    override?: string,
  ) => {
    const answer = (override ?? effectiveAnswerFor(q.id, q.choices)).trim();
    if (decision === 'answer' && !answer) return;
    const prevDraft = drafts[q.id];
    const prevChoice = selectedChoices[q.id];
    clearEntry(q.id);
    setBusyId(q.id);
    try {
      const ok = await onRespondQuestion(q, decision, answer || undefined);
      if (ok === false) {
        if (prevDraft !== undefined) {
          setDrafts((prev) => ({ ...prev, [q.id]: prevDraft }));
        }
        if (prevChoice !== undefined) {
          setSelectedChoices((prev) => ({ ...prev, [q.id]: prevChoice }));
        }
      }
    } finally {
      setBusyId((cur) => (cur === q.id ? null : cur));
    }
  };

  const submitBotReq = async (
    req: BotRequestDto,
    decision: 'answer' | 'approve' | 'reject' | 'cancel',
    override?: string,
  ) => {
    if (!onRespondBotRequest) return;
    const answer = (
      override ??
      (req.kind === 'propose' ? (drafts[req.id] ?? '') : effectiveAnswerFor(req.id, req.choices))
    ).trim();
    if (decision === 'answer' && !answer) return;
    const prevDraft = drafts[req.id];
    const prevChoice = selectedChoices[req.id];
    clearEntry(req.id);
    setBusyId(req.id);
    try {
      const ok = await onRespondBotRequest(req, decision, answer || undefined);
      if (ok === false) {
        if (prevDraft !== undefined) {
          setDrafts((prev) => ({ ...prev, [req.id]: prevDraft }));
        }
        if (prevChoice !== undefined) {
          setSelectedChoices((prev) => ({ ...prev, [req.id]: prevChoice }));
        }
      }
    } finally {
      setBusyId((cur) => (cur === req.id ? null : cur));
    }
  };

  const pager =
    total > 1 ? (
      <span className="anix-prompt-pager" data-testid="prompt-queue-pager">
        <button
          type="button"
          className="anix-prompt-pager-btn"
          data-testid="prompt-queue-prev"
          aria-label={t('ask_async.prev_card')}
          title={t('ask_async.prev_card')}
          disabled={effectiveIndex <= 0}
          onClick={() => setActiveIndex(stepQueueIndex(effectiveIndex, -1, total))}
        >
          <ChevronLeft size={13} />
        </button>
        <span className="anix-prompt-pager-count" data-testid="prompt-queue-count">
          {effectiveIndex + 1} / {total}
        </span>
        <button
          type="button"
          className="anix-prompt-pager-btn"
          data-testid="prompt-queue-next"
          aria-label={t('ask_async.next_card')}
          title={t('ask_async.next_card')}
          disabled={effectiveIndex >= total - 1}
          onClick={() => setActiveIndex(stepQueueIndex(effectiveIndex, 1, total))}
        >
          <ChevronRight size={13} />
        </button>
      </span>
    ) : null;

  if (current.kind === 'question') {
    const q = current.q;
    const busy = busyId === q.id;
    const canApprove = q.can_approve !== false;
    const val = drafts[q.id] ?? '';
    const activeChoice = val.trim() ? null : (selectedChoices[q.id] ?? q.choices?.[0] ?? null);
    const answerReady = Boolean(effectiveAnswerFor(q.id, q.choices));

    return (
      <div className="anix-approval-outer" role="region" aria-label={t('ask_async.region_label')}>
        <PromptCard
          key={q.id}
          tone="question"
          icon={<HelpCircle size={15} style={{ flex: 'none' }} />}
          title={q.title}
          meta={
            <>
              {pager}
              <span className="anix-prompt-strip-badge">{t('ask_async.badge')}</span>
            </>
          }
          body={
            <div className="anix-prompt-stack">
              {q.prompt && (
                <div className="anix-prompt-message">{renderInlineCodeText(q.prompt)}</div>
              )}
              {!canApprove ? (
                <div className="anix-prompt-restricted">{t('bots.approval_restricted')}</div>
              ) : (
                <>
                  {q.choices && q.choices.length > 0 && (
                    <div className="anix-prompt-options">
                      {q.choices.map((ch) => {
                        const selected = activeChoice === ch;
                        return (
                          <label
                            key={ch}
                            className={`anix-prompt-option${selected ? ' is-selected' : ''}`}
                          >
                            <input
                              type="radio"
                              name={`async-q-${q.id}`}
                              checked={selected}
                              disabled={busy}
                              onChange={() => {
                                setSelectedChoices((prev) => ({ ...prev, [q.id]: ch }));
                                setDrafts((prev) => ({ ...prev, [q.id]: '' }));
                              }}
                            />
                            <span>{ch}</span>
                          </label>
                        );
                      })}
                    </div>
                  )}
                  <input
                    type="text"
                    className="anix-modal-input anix-prompt-text-input"
                    placeholder={
                      q.choices && q.choices.length > 0
                        ? t('elicitation.other_placeholder')
                        : t('bots.req_answer_ph')
                    }
                    value={val}
                    disabled={busy}
                    onChange={(e) => setDrafts((prev) => ({ ...prev, [q.id]: e.target.value }))}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && !e.shiftKey && answerReady) {
                        e.preventDefault();
                        void submitQuestion(q, 'answer');
                      }
                    }}
                  />
                </>
              )}
            </div>
          }
          actions={
            canApprove ? (
              <>
                <button
                  type="button"
                  className="anix-btn-ghost"
                  disabled={busy}
                  onClick={() => void submitQuestion(q, 'cancel')}
                >
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn-primary"
                  disabled={busy || !answerReady}
                  onClick={() => void submitQuestion(q, 'answer')}
                >
                  {t('bots.req_send_answer')}
                </button>
              </>
            ) : undefined
          }
        />
      </div>
    );
  }

  const req = current.req;
  const busy = busyId === req.id;
  const canApprove = req.can_approve !== false;
  const isPropose = req.kind === 'propose';
  const val = drafts[req.id] ?? '';
  const activeChoice =
    isPropose || val.trim() ? null : (selectedChoices[req.id] ?? req.choices?.[0] ?? null);
  const answerReady = isPropose || Boolean(effectiveAnswerFor(req.id, req.choices));

  return (
    <div className="anix-approval-outer" role="region" aria-label={t('ask_async.region_label')}>
      <PromptCard
        key={req.id}
        tone={isPropose ? 'warn' : 'question'}
        icon={
          isPropose ? (
            <ShieldAlert size={15} style={{ flex: 'none' }} />
          ) : (
            <HelpCircle size={15} style={{ flex: 'none' }} />
          )
        }
        title={req.title}
        meta={
          <>
            {pager}
            <span className="anix-prompt-strip-badge">
              {isPropose ? t('bots.req_kind_propose') : t('bots.req_kind_ask')}
            </span>
          </>
        }
        body={
          <div className="anix-prompt-stack">
            {req.prompt && (
              <div className="anix-prompt-message">{renderInlineCodeText(req.prompt)}</div>
            )}
            {req.action?.cmd && <pre className="anix-approval-cmd">$ {req.action.cmd}</pre>}
            {!canApprove ? (
              <div className="anix-prompt-restricted">{t('bots.approval_restricted')}</div>
            ) : (
              <>
                {!isPropose && req.choices && req.choices.length > 0 && (
                  <div className="anix-prompt-options">
                    {req.choices.map((ch) => {
                      const selected = activeChoice === ch;
                      return (
                        <label
                          key={ch}
                          className={`anix-prompt-option${selected ? ' is-selected' : ''}`}
                        >
                          <input
                            type="radio"
                            name={`bot-req-${req.id}`}
                            checked={selected}
                            disabled={busy}
                            onChange={() => {
                              setSelectedChoices((prev) => ({ ...prev, [req.id]: ch }));
                              setDrafts((prev) => ({ ...prev, [req.id]: '' }));
                            }}
                          />
                          <span>{ch}</span>
                        </label>
                      );
                    })}
                  </div>
                )}
                <input
                  type="text"
                  className="anix-modal-input anix-prompt-text-input"
                  placeholder={
                    isPropose
                      ? t('bots.req_note_ph')
                      : req.choices && req.choices.length > 0
                        ? t('elicitation.other_placeholder')
                        : t('bots.req_answer_ph')
                  }
                  value={val}
                  disabled={busy}
                  onChange={(e) => setDrafts((prev) => ({ ...prev, [req.id]: e.target.value }))}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && !isPropose && answerReady) {
                      e.preventDefault();
                      void submitBotReq(req, 'answer');
                    }
                  }}
                />
              </>
            )}
          </div>
        }
        actions={
          canApprove ? (
            isPropose ? (
              <>
                <button
                  type="button"
                  className="anix-btn-ghost"
                  disabled={busy}
                  onClick={() => void submitBotReq(req, 'cancel')}
                >
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn-ghost danger"
                  disabled={busy}
                  onClick={() => void submitBotReq(req, 'reject')}
                >
                  {t('bots.req_reject')}
                </button>
                <button
                  type="button"
                  className="anix-btn-primary"
                  disabled={busy}
                  onClick={() => void submitBotReq(req, 'approve')}
                >
                  {t('bots.req_approve')}
                </button>
              </>
            ) : (
              <>
                <button
                  type="button"
                  className="anix-btn-ghost"
                  disabled={busy}
                  onClick={() => void submitBotReq(req, 'cancel')}
                >
                  {t('common.cancel')}
                </button>
                <button
                  type="button"
                  className="anix-btn-primary"
                  disabled={busy || !answerReady}
                  onClick={() => void submitBotReq(req, 'answer')}
                >
                  {t('bots.req_send_answer')}
                </button>
              </>
            )
          ) : undefined
        }
      />
    </div>
  );
}
