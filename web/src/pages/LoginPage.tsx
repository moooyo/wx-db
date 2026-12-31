import { useEffect, useRef, useState, type KeyboardEvent } from 'react';
import { Action, Field, Page } from '../glass/ui';
import { ApiError, apiFetch, isConnectivityError } from '../lib/api';

/**
 * Token login screen matching `design/Login.dc.html` and `spec/09-login.md`.
 */
export function LoginPage({ onSuccess }: { onSuccess: () => void }) {
  const [token, setToken] = useState('');
  const [shown, setShown] = useState(false);
  const [err, setErr] = useState('');
  const inputRef = useRef<HTMLInputElement>(null);
  const btnWrapRef = useRef<HTMLDivElement>(null);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    inputRef.current?.focus();
    return () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    };
  }, []);

  const act = async () => {
    const cleaned = token.trim();
    setErr('');
    if (!cleaned) {
      inputRef.current?.focus();
      throw new Error('请输入访问令牌');
    }
    try {
      await apiFetch('/api/auth/login', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: cleaned }),
      });
    } catch (e) {
      if (isConnectivityError(e, '/api/auth/login')) {
        throw new Error('连不上服务器');
      }
      if (e instanceof ApiError && e.status === 429) {
        throw new Error('尝试次数过多，请稍后再试');
      }
      if (e instanceof ApiError && e.status === 401) {
        throw new Error('令牌不正确');
      }
      throw new Error('连不上服务器');
    }
    timerRef.current = window.setTimeout(() => {
      onSuccess();
    }, 400);
  };

  const onKeyDown = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'Enter' && !e.nativeEvent.isComposing) {
      e.preventDefault();
      btnWrapRef.current?.querySelector<HTMLButtonElement>('button')?.click();
    }
  };

  return (
    <Page className="login">
      <section className="blank" aria-label="登录">
        <div>
          <img src="/favicon.svg" alt="wx-db" className="logo" />
          <h1>登录 wx-db</h1>
          <div className="tk">
            <Field
              value={token}
              onChange={(v) => {
                setToken(v);
                if (err) setErr('');
              }}
              onKeyDown={onKeyDown}
              placeholder="访问令牌"
              label="访问令牌"
              icon="key"
              type={shown ? 'text' : 'password'}
              autoComplete="current-password"
              autoFocus
              focus={inputRef}
              fixed
              fill
              inputClassName="!pr-11"
            />
            <button
              type="button"
              className="icon-btn"
              aria-label={shown ? '隐藏令牌' : '显示令牌'}
              aria-pressed={shown}
              onClick={() => setShown((s) => !s)}
            >
              <svg className="i" viewBox="0 0 24 24" aria-hidden="true">
                <path d="M3 12s3.300-6 9-6 9 6 9 6-3.300 6-9 6-9-6-9-6ZM12 9.500a2.500 2.500 0 1 0 0 5 2.500 2.500 0 0 0 0-5Z" />
                {shown && <path d="M4.500 4.500l15 15" />}
              </svg>
            </button>
          </div>
          <div ref={btnWrapRef}>
            <Action
              text="登录"
              pending="正在验证"
              done="已登录"
              main
              fill
              onAct={act}
              onFail={(e) => {
                setErr(e instanceof Error ? e.message : '登录失败');
                window.setTimeout(() => inputRef.current?.focus(), 60);
              }}
            />
          </div>
          <p className="err" role="alert">
            {err}
          </p>
        </div>
      </section>
    </Page>
  );
}
