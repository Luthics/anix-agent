import { Fragment, type ReactNode } from 'react';

/** Render lightweight inline `code` spans cleanly without raw backticks. */
export function renderInlineCodeText(text: string) {
  const parts = text.split(/(`[^`\n]+`)/g);
  return parts.map((part, idx) => {
    if (part.length >= 2 && part.startsWith('`') && part.endsWith('`')) {
      return (
        <code key={idx} className="anix-prompt-inline-code">
          {part.slice(1, -1)}
        </code>
      );
    }
    return <Fragment key={idx}>{part}</Fragment>;
  });
}

export interface PromptCardProps {
  tone?: 'warn' | 'question';
  icon: ReactNode;
  title: ReactNode;
  meta?: ReactNode;
  expanded?: boolean;
  body: ReactNode;
  actions?: ReactNode;
}

/**
 * Shared interactive prompt card used by ApprovalBanner, ElicitationBanner,
 * and AsyncQuestionsBanner so sync approvals, sync ask_user forms, and async
 * Bot/session questions speak one unified visual language.
 */
export function PromptCard({
  tone = 'warn',
  icon,
  title,
  meta,
  expanded = false,
  body,
  actions,
}: PromptCardProps) {
  const cardClass = [
    'anix-approval-card',
    tone === 'question' ? 'is-elicitation' : '',
    expanded ? 'is-expanded' : '',
  ]
    .filter(Boolean)
    .join(' ');

  return (
    <div className={cardClass}>
      <div className="anix-approval-strip">
        <span className="anix-approval-strip-title">
          {icon}
          <span>{title}</span>
        </span>
        {meta && <span className="anix-approval-strip-meta">{meta}</span>}
      </div>
      <div className="anix-approval-body">{body}</div>
      {actions && <div className="anix-approval-actions">{actions}</div>}
    </div>
  );
}
