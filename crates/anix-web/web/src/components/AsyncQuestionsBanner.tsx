import { useState } from 'react';
import { HelpCircle, ShieldAlert } from 'lucide-react';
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
  ) => Promise<void>;
  onRespondBotRequest?: (
    req: BotRequestDto,
    decision: 'answer' | 'approve' | 'reject' | 'cancel',
    answer?: string,
  ) => Promise<void>;
}

/**
 * Persistent non-blocking `ask_user` & Bot `ask`/`propose` cards pinned above the composer,
 * sharing the exact same `<PromptCard>` visual language and controls as `ElicitationBanner`
 * and `ApprovalBanner`.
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

  const pendingQuestions = questions.filter((q) => q.status === 'pending');
  const pendingBotReqs = botRequests.filter((r) => r.status === 'pending');

  if (pendingQuestions.length === 0 && pendingBotReqs.length === 0) return null;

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
    setBusyId(q.id);
    try {
      await onRespondQuestion(q, decision, answer || undefined);
      clearEntry(q.id);
    } finally {
      setBusyId(null);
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
    setBusyId(req.id);
    try {
      await onRespondBotRequest(req, decision, answer || undefined);
      clearEntry(req.id);
    } finally {
      setBusyId(null);
    }
  };

  return (
    <div className="anix-approval-outer" role="region" aria-label={t('ask_async.region_label')}>
      {pendingQuestions.map((q) => {
        const busy = busyId === q.id;
        const canApprove = q.can_approve !== false;
        const val = drafts[q.id] ?? '';
        const activeChoice = val.trim() ? null : (selectedChoices[q.id] ?? q.choices?.[0] ?? null);
        const answerReady = Boolean(effectiveAnswerFor(q.id, q.choices));

        return (
          <PromptCard
            key={q.id}
            tone="question"
            icon={<HelpCircle size={15} style={{ flex: 'none' }} />}
            title={q.title}
            meta={<span className="anix-prompt-strip-badge">{t('ask_async.badge')}</span>}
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
        );
      })}

      {pendingBotReqs.map((req) => {
        const busy = busyId === req.id;
        const canApprove = req.can_approve !== false;
        const isPropose = req.kind === 'propose';
        const val = drafts[req.id] ?? '';
        const activeChoice =
          isPropose || val.trim() ? null : (selectedChoices[req.id] ?? req.choices?.[0] ?? null);
        const answerReady = isPropose || Boolean(effectiveAnswerFor(req.id, req.choices));

        return (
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
              <span className="anix-prompt-strip-badge">
                {isPropose ? t('bots.req_kind_propose') : t('bots.req_kind_ask')}
              </span>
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
        );
      })}
    </div>
  );
}
