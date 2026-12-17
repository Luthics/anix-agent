import { useState } from 'react';
import { Maximize2, Minimize2, ShieldAlert } from 'lucide-react';
import { useI18n } from '../lib/i18n';
import type { ApprovalDecision, ApprovalSummary } from '../types';

interface ApprovalBannerProps {
  approvals: ApprovalSummary[];
  onResolve: (approvalId: string, decision: ApprovalDecision) => void;
}

export function ApprovalBanner({ approvals, onResolve }: ApprovalBannerProps) {
  const { t } = useI18n();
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
    <div className="anix-approval-outer">
      <div className={`anix-approval-card${isExpanded ? ' is-expanded' : ''}`}>
        <div className="anix-approval-strip">
          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 7, minWidth: 0 }}>
            <ShieldAlert size={15} style={{ flex: 'none' }} />
            <span>
              Command approval required [{front.worker_id}]
              {approvals.length > 1 ? ` · +${approvals.length - 1} queued` : ''}
            </span>
          </span>
          <span className="anix-approval-strip-meta">
            <span className="anix-approval-cwd" title={front.cwd}>
              {front.cwd}
            </span>
            {isLongCmd && !isEditing && (
              <button
                type="button"
                className="anix-approval-expand-btn"
                onClick={() => setExpandedId(isExpanded ? null : front.approval_id)}
              >
                {isExpanded ? <Minimize2 size={11} /> : <Maximize2 size={11} />}
                <span>{isExpanded ? 'Collapse' : `Expand (${lineCount}L)`}</span>
              </button>
            )}
          </span>
        </div>

        <div className="anix-approval-body">
          {isEditing ? (
            <>
              <textarea
                className="anix-approval-editor"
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
              <span className="anix-approval-editor-hint">
                {t('approval.editor_hint')}
              </span>
            </>
          ) : (
            <pre className="anix-approval-cmd">$ {front.cmd}</pre>
          )}
        </div>

        <div className="anix-approval-actions">
          {isEditing ? (
            <>
              <button
                type="button"
                className="anix-btn-ghost"
                onClick={() => setEditingId(null)}
              >
                {t('common.cancel')}
              </button>
              <button
                type="button"
                className="anix-btn-primary"
                onClick={submitEdited}
              >
                {t('approval.run_edited')}
              </button>
            </>
          ) : (
            <>
              <button
                type="button"
                className="anix-btn-ghost danger"
                onClick={() =>
                  onResolve(front.approval_id, { action: 'deny', reason: 'Denied by user in WebUI' })
                }
              >
                {t('approval.deny')}
              </button>
              {front.editable !== false && (
                <button
                  type="button"
                  className="anix-btn-ghost"
                  onClick={() => {
                    setEditedCmd(front.cmd);
                    setEditingId(front.approval_id);
                  }}
                >
                  {t('common.edit')}
                </button>
              )}
              {front.always_allow_bin && (
                <>
                  <button
                    type="button"
                    className="anix-btn-ghost"
                    onClick={() => onResolve(front.approval_id, { action: 'allow_always_session' })}
                  >
                    {t('approval.allow_bin_session', { bin: front.always_allow_bin })}
                  </button>
                  <button
                    type="button"
                    className="anix-btn-ghost"
                    onClick={() => onResolve(front.approval_id, { action: 'allow_always_persistent' })}
                  >
                    {t('approval.always')}
                  </button>
                </>
              )}
              <button
                type="button"
                className="anix-btn-primary"
                onClick={() => onResolve(front.approval_id, { action: 'allow_once' })}
              >
                {t('approval.allow_once')}
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
