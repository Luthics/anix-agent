import { useState } from 'react';
import { ShieldAlert } from 'lucide-react';
import type { ApprovalDecision, ApprovalSummary } from '../types';

interface ApprovalBannerProps {
  approvals: ApprovalSummary[];
  onResolve: (approvalId: string, decision: ApprovalDecision) => void;
}

export function ApprovalBanner({ approvals, onResolve }: ApprovalBannerProps) {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editedCmd, setEditedCmd] = useState('');

  if (approvals.length === 0) return null;
  const front = approvals[0];
  const isEditing = editingId === front.id;

  return (
    <div className="dsw-dock-wrap">
      <div className="dsw-approval-card">
        <div className="dsw-approval-head">
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <ShieldAlert size={15} />
            <span>
              Command approval required [{front.worker_id}]
              {approvals.length > 1 ? ` (+${approvals.length - 1} queued)` : ''}
            </span>
          </span>
          <span
            style={{
              fontFamily: 'var(--dsw-font-mono)',
              fontSize: 11,
              fontWeight: 400,
              color: 'var(--dsw-text-muted)',
            }}
          >
            {front.cwd}
          </span>
        </div>

        {isEditing ? (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8, marginBottom: 10 }}>
            <input
              type="text"
              className="dsw-input"
              style={{ fontFamily: 'var(--dsw-font-mono)', fontSize: 12 }}
              value={editedCmd}
              autoFocus
              onChange={(e) => setEditedCmd(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && editedCmd.trim()) {
                  onResolve(front.id, { action: 'edit', cmd: editedCmd.trim() });
                  setEditingId(null);
                }
                if (e.key === 'Escape') setEditingId(null);
              }}
            />
            <div className="dsw-approval-actions">
              <button
                type="button"
                className="dsw-btn-primary"
                style={{ height: 28, fontSize: 12 }}
                onClick={() => {
                  if (!editedCmd.trim()) return;
                  onResolve(front.id, { action: 'edit', cmd: editedCmd.trim() });
                  setEditingId(null);
                }}
              >
                Run edited command
              </button>
              <button
                type="button"
                className="dsw-btn-secondary"
                style={{ height: 28, fontSize: 12 }}
                onClick={() => setEditingId(null)}
              >
                Cancel
              </button>
            </div>
          </div>
        ) : (
          <>
            <pre className="dsw-approval-cmd">$ {front.cmd}</pre>
            <div className="dsw-approval-actions">
              <button
                type="button"
                className="dsw-btn-primary"
                style={{ height: 28, fontSize: 12 }}
                onClick={() => onResolve(front.id, { action: 'allow_once' })}
              >
                Allow once
              </button>
              {front.always_allow_bin && (
                <>
                  <button
                    type="button"
                    className="dsw-btn-secondary"
                    style={{ height: 28, fontSize: 12 }}
                    onClick={() => onResolve(front.id, { action: 'allow_always_session' })}
                  >
                    Allow `{front.always_allow_bin}` (session)
                  </button>
                  <button
                    type="button"
                    className="dsw-btn-secondary"
                    style={{ height: 28, fontSize: 12 }}
                    onClick={() => onResolve(front.id, { action: 'allow_always_persistent' })}
                  >
                    Always allow
                  </button>
                </>
              )}
              <button
                type="button"
                className="dsw-btn-secondary"
                style={{ height: 28, fontSize: 12 }}
                onClick={() => {
                  setEditedCmd(front.cmd);
                  setEditingId(front.id);
                }}
              >
                Edit
              </button>
              <button
                type="button"
                className="dsw-btn-secondary"
                style={{ height: 28, fontSize: 12, color: 'var(--dsw-danger)' }}
                onClick={() =>
                  onResolve(front.id, { action: 'deny', reason: 'Denied by user in WebUI' })
                }
              >
                Deny
              </button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
