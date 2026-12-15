import { useEffect, useRef, useState } from 'preact/hooks';
import { ArrowRight, Loader2 } from 'lucide-preact';
import { apiFetch } from '../lib/api';
import { mountLiquidWebGL } from '../lib/liquidGlass';

const HEX_BG = Array.from({ length: 40 }, (_, i) => {
  const seed = (i + 1) * 2654435761;
  return Array.from({ length: 16 }, (__, j) =>
    (((seed ^ (j * 2246822519)) >>> 0).toString(16).padStart(8, '0'))
  ).join(' ');
}).join('\n');

export function LoginPage({ onSuccess }) {
  const [token, setToken] = useState('');
  const [phase, setPhase] = useState('idle'); // idle | verifying | error | done
  const [errMsg, setErrMsg] = useState('');
  const [shaking, setShaking] = useState(false);
  const inputRef = useRef(null);
  const canvasRef = useRef(null);

  useEffect(() => {
    return mountLiquidWebGL(canvasRef.current);
  }, []);

  const triggerShake = (msg) => {
    setErrMsg(msg);
    setPhase('error');
    setShaking(true);
    setTimeout(() => setShaking(false), 380);
  };

  const handleSubmit = async (e) => {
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
      if (err.status === 429) {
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
      <canvas
        ref={canvasRef}
        aria-hidden="true"
        style={{
          position: 'absolute',
          inset: 0,
          width: '100%',
          height: '100%',
          pointerEvents: 'none',
        }}
      />
      <div class="login-hex-bg" aria-hidden="true">
        {HEX_BG}
      </div>

      <div class="login-center">
        <div
          style={{
            width: '56px',
            height: '56px',
            borderRadius: '18px',
            background: '#F4F4F2',
            color: '#0E0E0D',
            fontFamily: 'var(--font-mono)',
            fontSize: '19px',
            fontWeight: 600,
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
          }}
        >
          wx
        </div>

        <h1
          class="serif"
          style={{
            margin: 0,
            fontSize: '32px',
            fontWeight: 600,
            letterSpacing: '0.02em',
            color: '#F4F4F2',
          }}
        >
          你的微信，只存在你这里。
        </h1>

        <form onSubmit={handleSubmit} style={{ display: 'flex', flexDirection: 'column', alignItems: 'center', gap: '12px' }}>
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
                  type="password"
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
          <div style={{ minHeight: '20px', fontSize: 'var(--fs-meta)', color: '#F59E94' }}>
            {errMsg}
          </div>
        </form>
      </div>

      <div class="login-foot">{window.location.host || '127.0.0.1:8787'}</div>
    </div>
  );
}
