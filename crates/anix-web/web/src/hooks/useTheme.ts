import { useCallback, useEffect, useState } from 'react';

export type ThemePref = 'system' | 'dark' | 'light';

function resolveTheme(pref: ThemePref): 'dark' | 'light' {
  if (pref === 'dark' || pref === 'light') return pref;
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export function useTheme() {
  const [pref, setPrefState] = useState<ThemePref>(() => {
    const saved = localStorage.getItem('anix.theme');
    if (saved === 'dark' || saved === 'light' || saved === 'system') return saved;
    return 'system';
  });

  const [resolved, setResolved] = useState<'dark' | 'light'>(() => resolveTheme(pref));

  useEffect(() => {
    const apply = () => {
      const next = resolveTheme(pref);
      setResolved(next);
      document.documentElement.dataset.theme = next;
      if (next === 'dark') {
        document.body.setAttribute('data-ds-dark-theme', '');
      } else {
        document.body.removeAttribute('data-ds-dark-theme');
      }
    };
    apply();
    if (pref !== 'system') return;
    const mq = window.matchMedia('(prefers-color-scheme: dark)');
    mq.addEventListener('change', apply);
    return () => mq.removeEventListener('change', apply);
  }, [pref]);

  const setPref = useCallback((next: ThemePref) => {
    localStorage.setItem('anix.theme', next);
    setPrefState(next);
  }, []);

  return { pref, resolved, setPref };
}
