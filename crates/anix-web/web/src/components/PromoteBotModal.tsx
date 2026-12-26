import { useEffect, useState } from 'react';
import { Bot, Sparkles, X } from 'lucide-react';
import { promoteSessionToBot } from '../api';
import { useI18n } from '../lib/i18n';
import type { BotListItemDto } from '../types';

interface PromoteBotModalProps {
  open: boolean;
  sessionId: string | null;
  defaultTitle: string;
  nodeId: string | null;
  onClose: () => void;
  onPromoted: (item: BotListItemDto) => void;
  onToast: (text: string, tone?: 'info' | 'error' | 'success') => void;
}

function suggestBotSlug(title: string, sessionId: string | null): string {
  const ascii = title
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 24);
  if (ascii.length >= 2) return ascii;
  const tail = (sessionId ?? 'session')
    .toLowerCase()
    .replace(/[^a-z0-9]/g, '')
    .slice(0, 10);
  return `bot-${tail || 'assistant'}`;
}

export function PromoteBotModal({
  open,
  sessionId,
  defaultTitle,
  nodeId,
  onClose,
  onPromoted,
  onToast,
}: PromoteBotModalProps) {
  const { t } = useI18n();
  const [name, setName] = useState('');
  const [botId, setBotId] = useState('');
  const [desc, setDesc] = useState('');
  const [instructions, setInstructions] = useState('');
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) return;
    const clean = defaultTitle.trim() || 'Personal Bot';
    setName(clean);
    setBotId(suggestBotSlug(clean, sessionId));
    setDesc('');
    setInstructions('');
  }, [open, defaultTitle, sessionId]);

  if (!open || !sessionId) return null;

  const handleSubmit = async () => {
    setSubmitting(true);
    try {
      const created = await promoteSessionToBot(
        sessionId,
        {
          id: botId.trim() || undefined,
          name: name.trim() || undefined,
          description: desc.trim() || undefined,
          instructions: instructions.trim() || undefined,
          mute_in_sidebar: true,
        },
        nodeId,
      );
      onToast(t('promote.toast_ok', { name: created.bot.name }), 'success');
      onPromoted(created);
      onClose();
    } catch (err) {
      onToast(err instanceof Error ? err.message : String(err), 'error');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      onClick={(e) => {
        if (e.target === e.currentTarget && !submitting) onClose();
      }}
    >
      <div className="anix-modal" style={{ maxWidth: 480, width: '92vw' }}>
        <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, fontWeight: 620, fontSize: 14.5 }}>
            <Bot size={16} />
            <span>{t('promote.title')}</span>
          </span>
          <button
            type="button"
            className="anix-icon-btn"
            disabled={submitting}
            onClick={onClose}
            aria-label={t('common.close')}
          >
            <X size={15} />
          </button>
        </div>
        <div className="anix-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <p className="anix-bots-section-sub" style={{ margin: 0, lineHeight: 1.5 }}>
            {t('promote.subtitle')}
          </p>
          <div className="anix-bots-grid-2">
            <label className="anix-bots-field">
              <span className="anix-bots-field-label">{t('bots.field_name')}</span>
              <input
                className="anix-input"
                value={name}
                autoFocus
                onChange={(e) => setName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && !submitting) {
                    e.preventDefault();
                    void handleSubmit();
                  }
                }}
              />
            </label>
            <label className="anix-bots-field">
              <span className="anix-bots-field-label">{t('bots.field_id')}</span>
              <input
                className="anix-input"
                placeholder="my-bot"
                value={botId}
                onChange={(e) => setBotId(e.target.value)}
              />
            </label>
          </div>
          <label className="anix-bots-field">
            <span className="anix-bots-field-label">{t('bots.field_desc')}</span>
            <input
              className="anix-input"
              value={desc}
              onChange={(e) => setDesc(e.target.value)}
            />
          </label>
          <label className="anix-bots-field">
            <span className="anix-bots-field-label">{t('bots.field_instructions')}</span>
            <textarea
              className="anix-input mono"
              rows={3}
              value={instructions}
              onChange={(e) => setInstructions(e.target.value)}
            />
          </label>
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button type="button" className="anix-btn" disabled={submitting} onClick={onClose}>
              {t('common.cancel')}
            </button>
            <button
              type="button"
              className="anix-btn primary"
              disabled={submitting || !name.trim()}
              onClick={() => void handleSubmit()}
            >
              <Sparkles size={13.5} />
              <span>{t('promote.submit')}</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
