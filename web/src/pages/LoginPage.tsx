import type { JSX } from 'preact';
import { useRef, useState } from 'preact/hooks';
import { ArrowRight, Eye, EyeOff, Loader2 } from 'lucide-preact';
import { ApiError, apiFetch } from '../lib/api';

const HEX_BG = Array.from({ length: 40 }, (_, i) => {
  const seed = (i + 1) * 2654435761;
  return Array.from({ length: 16 }, (__, j) =>
    ((seed ^ (j * 2246822519)) >>> 0).toString(16).padStart(8, '0')
  ).join(' ');
}).join('\n');

export function LoginPage({ onSuccess }: { onSuccess: () => void }) {
  const [token, setToken] = useState('');
  const [showToken, setShowToken] = useState(false);
  const [phase, setPhase] = useState<'idle' | 'verifying' | 'error' | 'done'>('idle');
  const [errMsg, setErrMsg] = useState('');
  const [shaking, setShaking] = useState(false);
  const inputRef = useRef<HTMLInputElement>(null);

  const triggerShake = (msg: string) => {
    setErrMsg(msg);
    setPhase('error');
    setShaking(true);
    setTimeout(() => setShaking(false), 380);
  };

  const handleSubmit = async (e: JSX.TargetedEvent<HTMLFormElement>) => {
    e.preventDefault();
    const cleaned = token.trim();
    if (!cleaned) {
      triggerShake('请输入访问令牌');
      inputRef.current?.focus();
      return;
    }
    setErrMsg('');
    setPhase('verifying');
    try {
      await apiFetch('/api/auth/login', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: cleaned }),
      });
      setPhase('done');
      setTimeout(() => onSuccess(), 360);
    } catch (err) {
      if (err instanceof ApiError && err.status === 429) {
        triggerShake('尝试过多，请稍后再试');
      } else {
        triggerShake('令牌不正确');
      }
      setTimeout(() => inputRef.current?.focus(), 60);
    }
  };

  const capsuleStyle =
    phase === 'verifying'
      ? { width: '64px', height: '64px', borderRadius: '32px' }
      : { width: 'min(400px, calc(100vw - 40px))', height: '56px', borderRadius: '28px' };

  return (
    <div class="login-page">
      <div
        aria-hidden="true"
        style={{
          position: 'absolute',
          inset: 0,
          background:
            'radial-gradient(60% 45% at 50% 35%, rgba(6, 179, 102, 0.16), transparent 72%), radial-gradient(45% 40% at 20% 80%, rgba(16, 185, 129, 0.10), transparent 70%)',
          pointerEvents: 'none',
        }}
      />
      <div class="login-hex-bg" aria-hidden="true">
        {HEX_BG}
      </div>

      <div class="login-center">
        <img
          src="/favicon.svg"
          alt="wx-db"
          width={60}
          height={60}
          style={{
            display: 'block',
            width: '60px',
            height: '60px',
            filter: 'drop-shadow(0 12px 28px rgba(6, 179, 102, 0.38))',
          }}
        />

        <h1
          class="serif"
          style={{
            margin: 0,
            fontSize: 'clamp(22px, 6.2vw, 32px)',
            fontWeight: 600,
            letterSpacing: '0.02em',
            color: '#F4F4F2',
            textWrap: 'balance',
            textAlign: 'center',
          }}
        >
          你的微信，只存在你这里。
        </h1>

        <form
          onSubmit={handleSubmit}
          style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: '12px' }}
        >
          <div
            class={`login-capsule island-morph ${phase === 'error' ? 'error' : ''} ${shaking ? 'shake' : ''}`}
            style={capsuleStyle}
          >
            {phase === 'verifying' ? (
              <Loader2 size={22} class="spin" aria-label="正在验证" />
            ) : phase === 'done' ? (
              <div style={{ display: 'flex', alignItems: 'center', gap: '12px', padding: '0 20px' }}>
                <span style={{ color: '#8AE3B8', fontWeight: 500 }}>欢迎回来</span>
                <button type="button" class="btn btn-jade btn-sm press" onClick={onSuccess}>
                  进入档案
                </button>
              </div>
            ) : (
              <>
                <input
                  ref={inputRef}
                  type={showToken ? 'text' : 'password'}
                  class="login-input"
                  value={token}
                  onInput={(e) => {
                    setToken(e.currentTarget.value);
                    if (phase === 'error') {
                      setPhase('idle');
                      setErrMsg('');
                    }
                  }}
                  placeholder="输入访问令牌"
                  autoFocus
                  aria-label="访问令牌"
                />
                <button
                  type="button"
                  class="press"
                  aria-label={showToken ? '隐藏访问令牌' : '显示访问令牌'}
                  title={showToken ? '隐藏令牌' : '显示令牌'}
                  onClick={() => setShowToken((v) => !v)}
                  style={{
                    width: '34px',
                    height: '34px',
                    marginRight: '4px',
                    borderRadius: '17px',
                    border: 0,
                    background: 'transparent',
                    color: 'rgba(244, 244, 242, 0.72)',
                    display: 'inline-flex',
                    alignItems: 'center',
                    justifyContent: 'center',
                    cursor: 'pointer',
                    flex: '0 0 34px',
                  }}
                >
                  {showToken ? (
                    <EyeOff size={16} aria-hidden="true" />
                  ) : (
                    <Eye size={16} aria-hidden="true" />
                  )}
                </button>
                <button
                  type="submit"
                  class="press"
                  aria-label="登录"
                  style={{
                    width: '40px',
                    height: '40px',
                    marginRight: '8px',
                    borderRadius: '20px',
                    border: 0,
                    background: '#F4F4F2',
                    color: '#0E0E0D',
                    display: 'inline-flex',
                    alignItems: 'center',
                    justifyContent: 'center',
                    cursor: 'pointer',
                    flex: '0 0 40px',
                  }}
                >
                  <ArrowRight size={17} aria-hidden="true" />
                </button>
              </>
            )}
          </div>
          <div
            role="alert"
            aria-live="polite"
            style={{ minHeight: '20px', fontSize: 'var(--fs-meta)', color: '#F59E94' }}
          >
            {errMsg}
          </div>
        </form>
      </div>

      <div class="login-foot">{window.location.host || '127.0.0.1:8787'}</div>
    </div>
  );
}
