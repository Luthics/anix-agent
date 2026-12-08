import { useEffect, useRef, useState } from 'react';
import { KeyRound, Loader2 } from 'lucide-react';

interface AuthTokenModalProps {
  open: boolean;
  onUnlock: (token: string) => Promise<boolean>;
}

export function AuthTokenModal({ open, onUnlock }: AuthTokenModalProps) {
  const [token, setToken] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (!open) return;
    setError(null);
    setSubmitting(false);
    const t = window.setTimeout(() => inputRef.current?.focus(), 40);
    return () => window.clearTimeout(t);
  }, [open]);

  if (!open) return null;

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = token.trim();
    if (!trimmed || submitting) return;
    setSubmitting(true);
    setError(null);
    const ok = await onUnlock(trimmed);
    setSubmitting(false);
    if (!ok) {
      setError('Invalid token — check `anix-agent web status` or your Hive cluster token.');
    } else {
      setToken('');
    }
  };

  return (
    <div className="dsh-modal-backdrop" role="dialog" aria-modal="true" aria-label="Authentication required">
      <form className="dsh-modal" style={{ maxWidth: 420 }} onSubmit={handleSubmit}>
        <div className="dsh-modal-header">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <KeyRound size={16} />
            <span style={{ fontWeight: 600, fontSize: 14.5 }}>Access Token Required</span>
          </div>
        </div>
        <div className="dsh-modal-body" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <p style={{ margin: 0, fontSize: 13, color: 'var(--dsw-alias-label-secondary)', lineHeight: 1.5 }}>
            This Anix WebUI host requires a token. Nodes joined to the same Hive mesh share the same{' '}
            <code style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12 }}>hive.toml</code> token
            (or run <code style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 12 }}>anix-agent web status</code>).
          </p>
          <div>
            <label className="dsh-field-label" htmlFor="anix-auth-token-input">
              Token
            </label>
            <input
              id="anix-auth-token-input"
              ref={inputRef}
              type="password"
              autoComplete="current-password"
              className="dsh-modal-input"
              style={{ fontFamily: 'var(--ds-font-family-code)', fontSize: 13 }}
              value={token}
              onChange={(e) => setToken(e.target.value)}
              placeholder="anix_..."
              disabled={submitting}
            />
          </div>
          {error && (
            <div style={{ fontSize: 12.5, color: 'var(--dsw-alias-state-error-primary)' }}>{error}</div>
          )}
          <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, marginTop: 4 }}>
            <button
              type="submit"
              className="dsh-btn primary"
              disabled={submitting || !token.trim()}
              style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}
            >
              {submitting && <Loader2 size={13} className="spin" />}
              {submitting ? 'Verifying…' : 'Unlock'}
            </button>
          </div>
        </div>
      </form>
    </div>
  );
}
