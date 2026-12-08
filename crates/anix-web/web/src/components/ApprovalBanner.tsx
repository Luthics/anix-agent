import { useState } from 'react';
import { Maximize2, Minimize2, ShieldAlert } from 'lucide-react';
import type { ApprovalDecision, ApprovalSummary } from '../types';

interface ApprovalBannerProps {
  approvals: ApprovalSummary[];
  onResolve: (approvalId: string, decision: ApprovalDecision) => void;
}

export function ApprovalBanner({ approvals, onResolve }: ApprovalBannerProps) {
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editedCmd, setEditedCmd] = useState('');
  const [expandedId, setExpandedId] = useState<string | null>(null);

  if (approvals.length === 0) return null;
  const front = approvals[0];
  const isEditing = editingId === front.approval_id;
  const isExpanded = expandedId === front.approval_id;
  const lineCount = front.cmd.split('\n').length;
  const isLongCmd = lineCount > 10 || front.cmd.length > 600;
  const editorRows = Math.min(10, Math.max(4, editedCmd.split('\n').length + 1));

  const submitEdited = () => {
    const trimmed = editedCmd.trim();
    if (!trimmed) return;
    onResolve(front.approval_id, { action: 'edit', cmd: trimmed });
    setEditingId(null);
  };

  return (
    <div className="dsh-approval-outer">
      <div className={`dsh-approval-card${isExpanded ? ' is-expanded' : ''}`}>
        <div className="dsh-approval-strip">
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
            <ShieldAlert size={15} style={{ flex: 'none' }} />
            <span>
              Command approval required [{front.worker_id}]
              {approvals.length > 1 ? ` · +${approvals.length - 1} queued` : ''}
            </span>
          </span>
          <span className="dsh-approval-strip-meta">
            <span className="dsh-approval-cwd" title={front.cwd}>
              {front.cwd}
            </span>
            {isLongCmd && !isEditing && (
              <button
                type="button"
                className="dsh-approval-expand-btn"
                onClick={() => setExpandedId(isExpanded ? null : front.approval_id)}
              >
                {isExpanded ? <Minimize2 size={11} /> : <Maximize2 size={11} />}
                <span>{isExpanded ? 'Collapse' : `Expand (${lineCount}L)`}</span>
              </button>
            )}
          </span>
        </div>

        <div className="dsh-approval-body">
          {isEditing ? (
            <>
              <textarea
                className="dsh-approval-editor"
                rows={editorRows}
                value={editedCmd}
                autoFocus
                spellCheck={false}
                onChange={(e) => setEditedCmd(e.target.value)}
                onKeyDown={(e) => {
                  if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
                    e.preventDefault();
                    submitEdited();
                  } else if (e.key === 'Escape') {
                    e.preventDefault();
                    setEditingId(null);
                  }
                }}
              />
              <span className="dsh-approval-editor-hint">
                Cmd/Ctrl+Enter to run · Esc to cancel
              </span>
            </>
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
                onClick={submitEdited}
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
