import { Fragment, useState } from 'react';
import { Check, HelpCircle, Send, ShieldAlert, X } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import type { AsyncQuestionDto, BotRequestDto } from '../types';

/** Render lightweight inline `code` spans cleanly without raw backticks. */
function renderInlineCodeText(text: string) {
  const parts = text.split(/(`[^`\n]+`)/g);
  return parts.map((part, idx) => {
    if (part.length >= 2 && part.startsWith('`') && part.endsWith('`')) {
      return (
        <code key={idx} className="anix-async-q-code">
          {part.slice(1, -1)}
        </code>
      );
    }
    return <Fragment key={idx}>{part}</Fragment>;
  });
}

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
 * Persistent non-blocking `ask_user` cards pinned cleanly above the chat composer.
 * Displays both universal session-level `request_user_input_async` questions and any
 * pending bot-level `ask`/`propose` requests without interrupting the chat flow.
 */
export function AsyncQuestionsBanner({
  questions,
  botRequests = [],
  onRespondQuestion,
  onRespondBotRequest,
}: AsyncQuestionsBannerProps) {
  const { t } = useI18n();
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [busyId, setBusyId] = useState<string | null>(null);

  const pendingQuestions = questions.filter((q) => q.status === 'pending');
  const pendingBotReqs = botRequests.filter((r) => r.status === 'pending');

  if (pendingQuestions.length === 0 && pendingBotReqs.length === 0) return null;

  const submitQuestion = async (
    q: AsyncQuestionDto,
    decision: 'answer' | 'cancel',
    override?: string,
  ) => {
    const answer = (override ?? drafts[q.id] ?? '').trim();
    if (decision === 'answer' && !answer) return;
    setBusyId(q.id);
    try {
      await onRespondQuestion(q, decision, answer || undefined);
      setDrafts((prev) => {
        const next = { ...prev };
        delete next[q.id];
        return next;
      });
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
    const answer = (override ?? drafts[req.id] ?? '').trim();
    if (decision === 'answer' && !answer) return;
    setBusyId(req.id);
    try {
      await onRespondBotRequest(req, decision, answer || undefined);
      setDrafts((prev) => {
        const next = { ...prev };
        delete next[req.id];
        return next;
      });
    } finally {
      setBusyId(null);
    }
  };

  return (
    <div className="anix-async-q-wrap" role="region" aria-label={t('ask_async.region_label')}>
      {pendingQuestions.map((q) => {
        const busy = busyId === q.id;
        const canApprove = q.can_approve !== false;
        const val = drafts[q.id] ?? '';
        return (
          <div key={q.id} className="anix-async-q-card">
            <div className="anix-async-q-head">
              <div className="anix-async-q-title">
                <HelpCircle size={14} className="anix-async-q-ico" />
                <span>{q.title}</span>
                <span className="anix-bots-code-chip">{t('ask_async.badge')}</span>
              </div>
              {canApprove && (
                <button
                  type="button"
                  className="anix-icon-btn"
                  disabled={busy}
                  title={t('common.cancel')}
                  onClick={() => void submitQuestion(q, 'cancel')}
                >
                  <X size={13} />
                </button>
              )}
            </div>
            {q.prompt && <div className="anix-async-q-prompt">{renderInlineCodeText(q.prompt)}</div>}
            {!canApprove ? (
              <div style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                {t('bots.approval_restricted')}
              </div>
            ) : (
              <>
                {q.choices && q.choices.length > 0 && (
                  <div className="anix-async-q-choices">
                    {q.choices.map((ch) => (
                      <button
                        key={ch}
                        type="button"
                        className="anix-btn sm"
                        disabled={busy}
                        onClick={() => void submitQuestion(q, 'answer', ch)}
                      >
                        {ch}
                      </button>
                    ))}
                  </div>
                )}
                <div className="anix-async-q-input-row">
                  <input
                    type="text"
                    className="anix-input"
                    placeholder={t('bots.req_answer_ph')}
                    value={val}
                    onChange={(e) => setDrafts((prev) => ({ ...prev, [q.id]: e.target.value }))}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && !e.shiftKey && val.trim()) {
                        e.preventDefault();
                        void submitQuestion(q, 'answer');
                      }
                    }}
                  />
                  <button
                    type="button"
                    className="anix-btn primary sm"
                    disabled={busy || !val.trim()}
                    onClick={() => void submitQuestion(q, 'answer')}
                  >
                    <Send size={12} />
                    <span>{t('bots.req_send_answer')}</span>
                  </button>
                </div>
              </>
            )}
          </div>
        );
      })}

      {pendingBotReqs.map((req) => {
        const busy = busyId === req.id;
        const canApprove = req.can_approve !== false;
        const isPropose = req.kind === 'propose';
        const val = drafts[req.id] ?? '';
        return (
          <div
            key={req.id}
            className={`anix-async-q-card${isPropose ? ' is-propose' : ''}`}
          >
            <div className="anix-async-q-head">
              <div className="anix-async-q-title">
                {isPropose ? (
                  <ShieldAlert size={14} color="var(--anix-alias-state-warn-primary)" />
                ) : (
                  <HelpCircle size={14} className="anix-async-q-ico" />
                )}
                <span>{req.title}</span>
                <span className={`anix-bots-code-chip${isPropose ? ' warn' : ''}`}>
                  {isPropose ? t('bots.req_kind_propose') : t('bots.req_kind_ask')}
                </span>
              </div>
              {canApprove && (
                <button
                  type="button"
                  className="anix-icon-btn"
                  disabled={busy}
                  title={t('common.cancel')}
                  onClick={() => void submitBotReq(req, 'cancel')}
                >
                  <X size={13} />
                </button>
              )}
            </div>
            {req.prompt && (
              <div className="anix-async-q-prompt">{renderInlineCodeText(req.prompt)}</div>
            )}
            {req.action?.cmd && <pre className="anix-bots-code-pre">{req.action.cmd}</pre>}
            {!canApprove ? (
              <div style={{ fontSize: 12, color: 'var(--anix-alias-label-tertiary)' }}>
                {t('bots.approval_restricted')}
              </div>
            ) : (
              <>
                {req.choices && req.choices.length > 0 && (
                  <div className="anix-async-q-choices">
                    {req.choices.map((ch) => (
                      <button
                        key={ch}
                        type="button"
                        className="anix-btn sm"
                        disabled={busy}
                        onClick={() => void submitBotReq(req, 'answer', ch)}
                      >
                        {ch}
                      </button>
                    ))}
                  </div>
                )}
                <div className="anix-async-q-input-row">
                  <input
                    type="text"
                    className="anix-input"
                    placeholder={isPropose ? t('bots.req_note_ph') : t('bots.req_answer_ph')}
                    value={val}
                    onChange={(e) => setDrafts((prev) => ({ ...prev, [req.id]: e.target.value }))}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' && !isPropose && val.trim()) {
                        e.preventDefault();
                        void submitBotReq(req, 'answer');
                      }
                    }}
                  />
                  {isPropose ? (
                    <>
                      <button
                        type="button"
                        className="anix-btn primary sm"
                        disabled={busy}
                        onClick={() => void submitBotReq(req, 'approve')}
                      >
                        <Check size={12.5} />
                        <span>{t('bots.req_approve')}</span>
                      </button>
                      <button
                        type="button"
                        className="anix-btn sm"
                        disabled={busy}
                        onClick={() => void submitBotReq(req, 'reject')}
                      >
                        {t('bots.req_reject')}
                      </button>
                    </>
                  ) : (
                    <button
                      type="button"
                      className="anix-btn primary sm"
                      disabled={busy || !val.trim()}
                      onClick={() => void submitBotReq(req, 'answer')}
                    >
                      <Send size={12} />
                      <span>{t('bots.req_send_answer')}</span>
                    </button>
                  )}
                </div>
              </>
            )}
          </div>
        );
      })}
    </div>
  );
}
