import { useMemo, useState } from 'react';
import { Bell, Bot, Check, CheckCheck, Send, ShieldAlert, Trash2, X } from 'lucide-react';
import type { NotificationRecordDto } from '../api';
import { useI18n } from '../lib/i18n';

type LevelFilter = 'all' | 'interrupt' | 'ambient' | 'digest';

function normalizeLevel(raw?: string): 'interrupt' | 'ambient' | 'digest' {
  const v = (raw ?? 'ambient').toLowerCase();
  if (v === 'interrupt' || v === 'digest') return v;
  return 'ambient';
}

function levelBadgeStyle(level: 'interrupt' | 'ambient' | 'digest'): { bg: string; fg: string } {
  switch (level) {
    case 'interrupt':
      return { bg: 'rgba(239, 68, 68, 0.16)', fg: '#ef4444' };
    case 'ambient':
      return { bg: 'rgba(59, 130, 246, 0.14)', fg: '#3b82f6' };
    case 'digest':
      return { bg: 'var(--anix-alias-bg-tertiary)', fg: 'var(--anix-alias-label-tertiary)' };
  }
}

interface NotificationInboxModalProps {
  open: boolean;
  notifications: NotificationRecordDto[];
  hasActiveSession: boolean;
  onClose: () => void;
  onAck: (id: string) => void;
  onDelete: (id: string) => void;
  onHandToAgent: (rec: NotificationRecordDto) => void;
  onOpenBot?: (botId: string) => void;
}

function formatTime(ms: number): string {
  if (!ms) return '';
  try {
    return new Date(ms).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  } catch {
    return '';
  }
}

export function NotificationInboxModal({
  open,
  notifications,
  hasActiveSession,
  onClose,
  onAck,
  onDelete,
  onHandToAgent,
  onOpenBot,
}: NotificationInboxModalProps) {
  const { t } = useI18n();
  const [levelFilter, setLevelFilter] = useState<LevelFilter>('all');

  const counts = useMemo(() => {
    const c = { all: notifications.length, interrupt: 0, ambient: 0, digest: 0 };
    for (const n of notifications) {
      c[normalizeLevel(n.level)] += 1;
    }
    return c;
  }, [notifications]);

  const filtered = useMemo(
    () =>
      levelFilter === 'all'
        ? notifications
        : notifications.filter((n) => normalizeLevel(n.level) === levelFilter),
    [notifications, levelFilter],
  );

  if (!open) return null;

  const unreadCount = notifications.filter((n) => !n.read).length;

  return (
    <div
      className="anix-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Hive Notification Inbox"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="anix-modal" style={{ maxWidth: 620, width: '92vw' }}>
        <div className="anix-modal-header" style={{ justifyContent: 'space-between' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Bell size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>
              Hive Reports &amp; Notifications
            </span>
            {unreadCount > 0 && (
              <span
                style={{
                  fontSize: 11,
                  padding: '1px 7px',
                  borderRadius: 999,
                  background: 'var(--anix-alias-state-error-primary)',
                  color: '#fff',
                  fontWeight: 600,
                }}
              >
                {unreadCount} unread
              </span>
            )}
          </div>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
            {unreadCount > 0 && (
              <button
                type="button"
                className="anix-btn"
                onClick={() => onAck('all')}
                style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 4 }}
              >
                <CheckCheck size={13} />
                Ack all
              </button>
            )}
            <button type="button" className="anix-icon-btn" onClick={onClose} aria-label="Close">
              <X size={15} />
            </button>
          </div>
        </div>

        <div
          className="anix-modal-body"
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: 10,
            maxHeight: '68vh',
            overflowY: 'auto',
          }}
        >
          <p
            style={{
              margin: 0,
              fontSize: 12,
              color: 'var(--anix-alias-label-tertiary)',
              lineHeight: 1.45,
            }}
          >
            Passive inbox for <code style={{ fontFamily: 'var(--anix-font-family-code)' }}>cap://notify</code>{' '}
            reports. Sender identity is cryptographically verified via APQT/1; reports never execute
            automatically until you explicitly hand one to a dev agent.
          </p>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            {(
              [
                { id: 'all', label: `${t('common.all')} (${counts.all})` },
                { id: 'interrupt', label: `${t('notify.level_interrupt')} (${counts.interrupt})` },
                { id: 'ambient', label: `${t('notify.level_ambient')} (${counts.ambient})` },
                { id: 'digest', label: `${t('notify.level_digest')} (${counts.digest})` },
              ] as const
            ).map((f) => (
              <button
                key={f.id}
                type="button"
                className={`anix-btn${levelFilter === f.id ? ' primary' : ''}`}
                style={{ fontSize: 11.5, padding: '3px 9px' }}
                onClick={() => setLevelFilter(f.id)}
              >
                {f.label}
              </button>
            ))}
          </div>

          {filtered.length === 0 ? (
            <div
              style={{
                padding: '28px 12px',
                textAlign: 'center',
                fontSize: 13,
                color: 'var(--anix-alias-label-tertiary)',
              }}
            >
              No notifications yet.
            </div>
          ) : (
            filtered.map((rec) => {
              const isUntrusted = rec.trust === 'untrusted_report';
              const level = normalizeLevel(rec.level);
              const lStyle = levelBadgeStyle(level);
              const levelText =
                level === 'interrupt'
                  ? t('notify.level_interrupt')
                  : level === 'digest'
                    ? t('notify.level_digest')
                    : t('notify.level_ambient');
              return (
                <div
                  key={rec.id}
                  style={{
                    padding: '11px 12px',
                    borderRadius: 10,
                    border: '1px solid var(--anix-alias-border-primary)',
                    background: rec.read
                      ? 'transparent'
                      : 'var(--anix-alias-bg-secondary)',
                    opacity: rec.read ? 0.78 : 1,
                    display: 'flex',
                    flexDirection: 'column',
                    gap: 8,
                  }}
                >
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      justifyContent: 'space-between',
                      gap: 8,
                      flexWrap: 'wrap',
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                      <span
                        style={{
                          fontSize: 10.5,
                          fontWeight: 600,
                          padding: '1px 7px',
                          borderRadius: 999,
                          background: lStyle.bg,
                          color: lStyle.fg,
                        }}
                      >
                        {levelText}
                      </span>
                      <span style={{ fontWeight: 600, fontSize: 13 }}>{rec.title}</span>
                      {rec.bot_id && (
                        <span
                          style={{
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 4,
                            fontFamily: 'var(--anix-font-family-code)',
                            fontSize: 11,
                            padding: '1px 6px',
                            borderRadius: 6,
                            background: 'var(--anix-alias-bg-tertiary)',
                          }}
                        >
                          <Bot size={11} />
                          {rec.bot_id}
                        </span>
                      )}
                      <span
                        style={{
                          fontFamily: 'var(--anix-font-family-code)',
                          fontSize: 11,
                          padding: '1px 6px',
                          borderRadius: 6,
                          background: 'var(--anix-alias-bg-tertiary)',
                        }}
                      >
                        from:{rec.from_node}
                      </span>
                      {isUntrusted && (
                        <span
                          style={{
                            display: 'inline-flex',
                            alignItems: 'center',
                            gap: 4,
                            fontSize: 11,
                            padding: '1px 6px',
                            borderRadius: 6,
                            background: 'rgba(245, 158, 11, 0.14)',
                            color: '#d97706',
                            fontWeight: 500,
                          }}
                        >
                          <ShieldAlert size={11} />
                          Untrusted Report
                        </span>
                      )}
                    </div>
                    <span style={{ fontSize: 11, color: 'var(--anix-alias-label-tertiary)' }}>
                      {formatTime(rec.created_at_ms)}
                    </span>
                  </div>

                  {rec.body && (
                    <pre
                      style={{
                        margin: 0,
                        whiteSpace: 'pre-wrap',
                        wordBreak: 'break-word',
                        fontFamily: 'var(--anix-font-family-code)',
                        fontSize: 12,
                        lineHeight: 1.45,
                        color: 'var(--anix-alias-label-secondary)',
                      }}
                    >
                      {rec.body}
                    </pre>
                  )}

                  <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 6, flexWrap: 'wrap' }}>
                    {rec.bot_id && rec.request_id && onOpenBot && (
                      <button
                        type="button"
                        className="anix-btn primary"
                        onClick={() => {
                          onOpenBot(rec.bot_id!);
                          onClose();
                        }}
                        style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 4 }}
                      >
                        <Bot size={12} />
                        {t('notify.open_request')}
                      </button>
                    )}
                    {!rec.read && (
                      <button
                        type="button"
                        className="anix-btn"
                        onClick={() => onAck(rec.id)}
                        style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 4 }}
                      >
                        <Check size={12} />
                        Ack
                      </button>
                    )}
                    <button
                      type="button"
                      className="anix-btn primary"
                      disabled={!hasActiveSession}
                      title={
                        hasActiveSession
                          ? 'Human-approved: forward this report to your active Dev Agent session'
                          : 'Open a chat session first to hand off this report'
                      }
                      onClick={() => onHandToAgent(rec)}
                      style={{ fontSize: 12, display: 'inline-flex', alignItems: 'center', gap: 4 }}
                    >
                      <Send size={12} />
                      Hand to Dev Agent
                    </button>
                    <button
                      type="button"
                      className="anix-icon-btn"
                      onClick={() => onDelete(rec.id)}
                      title="Delete notification"
                      aria-label="Delete notification"
                    >
                      <Trash2 size={13} />
                    </button>
                  </div>
                </div>
              );
            })
          )}
        </div>
      </div>
    </div>
  );
}
