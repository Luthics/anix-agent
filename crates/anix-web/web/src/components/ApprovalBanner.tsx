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
  const isEditing = editingId === front.approval_id;

  return (
    <div className="dsh-approval-outer">
      <div className="dsh-approval-card">
        <div className="dsh-approval-strip">
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
            <ShieldAlert size={15} />
            <span>
              Command approval required [{front.worker_id}]
              {approvals.length > 1 ? ` · +${approvals.length - 1} queued` : ''}
            </span>
          </span>
          <span
            style={{
              fontFamily: 'var(--ds-font-family-code)',
              fontSize: 11.5,
              fontWeight: 400,
              opacity: 0.85,
            }}
          >
            {front.cwd}
          </span>
        </div>

        <div className="dsh-approval-body">
          {isEditing ? (
            <input
              type="text"
              className="dsh-modal-input"
              style={{ height: 38, fontFamily: 'var(--ds-font-family-code)', fontSize: 12.5 }}
              value={editedCmd}
              autoFocus
              onChange={(e) => setEditedCmd(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && editedCmd.trim()) {
                  onResolve(front.approval_id, { action: 'edit', cmd: editedCmd.trim() });
                  setEditingId(null);
                }
                if (e.key === 'Escape') setEditingId(null);
              }}
            />
          ) : (
            <pre className="dsh-approval-cmd">$ {front.cmd}</pre>
          )}
        </div>

        <div className="dsh-approval-actions">
          {isEditing ? (
            <>
              <button
                type="button"
                className="dsh-btn-ghost"
                onClick={() => setEditingId(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="dsh-btn-primary"
                onClick={() => {
                  if (!editedCmd.trim()) return;
                  onResolve(front.approval_id, { action: 'edit', cmd: editedCmd.trim() });
                  setEditingId(null);
                }}
              >
                Run edited
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                className="dsh-btn-ghost danger"
                onClick={() =>
                  onResolve(front.approval_id, { action: 'deny', reason: 'Denied by user in WebUI' })
                }
              >
                Deny
              </button>
              <button
                type="button"
                className="dsh-btn-ghost"
                onClick={() => {
                  setEditedCmd(front.cmd);
                  setEditingId(front.approval_id);
                }}
              >
                Edit
              </button>
              {front.always_allow_bin && (
                <>
                  <button
                    type="button"
                    className="dsh-btn-ghost"
                    onClick={() => onResolve(front.approval_id, { action: 'allow_always_session' })}
                  >
                    Allow `{front.always_allow_bin}` (session)
                  </button>
                  <button
                    type="button"
                    className="dsh-btn-ghost"
                    onClick={() => onResolve(front.approval_id, { action: 'allow_always_persistent' })}
                  >
                    Always
                  </button>
                </>
              )}
              <button
                type="button"
                className="dsh-btn-primary"
                onClick={() => onResolve(front.approval_id, { action: 'allow_once' })}
              >
                Allow once
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
