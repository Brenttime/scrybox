// Scan Lab harness: mounts ONLY the production FastScanner (same component,
// same clientScan worker, same telemetry) without the rest of the app, so
// scanner changes can be built and tried in seconds. Not part of the app build.
import React, { useState } from 'react';
import ReactDOM from 'react-dom/client';
import FastScanner from '../components/FastScanner.jsx';
import { I18nProvider } from '../utils/i18n.jsx';
import '../index.css';

// Same auth contract as App.jsx's interceptor: Bearer on /api/*.
const originalFetch = window.fetch;
window.fetch = (input, options = {}) => {
  const url = typeof input === 'string' ? input : (input && input.url) || '';
  const token = localStorage.getItem('bindarr_token');
  const opts = { ...options };
  if (token && url.startsWith('/api/') && !url.includes('/api/auth/login')) {
    opts.headers = { ...opts.headers, Authorization: `Bearer ${token}` };
  }
  return originalFetch(input, opts).then((r) => {
    if (r.status === 401 && url.startsWith('/api/') && !url.includes('/api/auth/login')) {
      localStorage.removeItem('bindarr_token');
      window.dispatchEvent(new Event('scanlab_logout'));
    }
    return r;
  });
};

function Login({ onDone }) {
  const [username, setU] = useState('');
  const [password, setP] = useState('');
  const [err, setErr] = useState('');
  const submit = async (e) => {
    e.preventDefault();
    setErr('');
    const r = await fetch('/api/auth/login', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ username, password }) });
    const j = await r.json().catch(() => ({}));
    if (!r.ok) return setErr(j.error || `login failed (${r.status})`);
    localStorage.setItem('bindarr_token', j.token);
    localStorage.setItem('bindarr_user', JSON.stringify(j.user));
    onDone();
  };
  return (
    <form onSubmit={submit} style={{ maxWidth: 320, margin: '15vh auto', display: 'grid', gap: 8 }}>
      <h2>Scan Lab login</h2>
      <input placeholder="username" value={username} onChange={(e) => setU(e.target.value)} autoComplete="username" />
      <input placeholder="password" type="password" value={password} onChange={(e) => setP(e.target.value)} autoComplete="current-password" />
      <button type="submit">Log in</button>
      {err && <div style={{ color: 'tomato' }}>{err}</div>}
    </form>
  );
}

function Harness() {
  const [authed, setAuthed] = useState(() => !!localStorage.getItem('bindarr_token'));
  const [toast, setToast] = useState(null);
  React.useEffect(() => {
    const off = () => setAuthed(false);
    window.addEventListener('scanlab_logout', off);
    return () => window.removeEventListener('scanlab_logout', off);
  }, []);
  if (!authed) return <Login onDone={() => setAuthed(true)} />;
  const showToast = (msg, type) => { setToast({ msg, type }); setTimeout(() => setToast(null), 3000); };
  return (
    <div style={{ padding: 8 }}>
      <div style={{ fontSize: 12, opacity: 0.7, marginBottom: 6 }}>
        Scan Lab build {import.meta.env.VITE_SCAN_BUILD} · writes to LIVE data on Send
      </div>
      <FastScanner onAddSuccess={() => {}} showToast={showToast} />
      {toast && <div className="toast" style={{ position: 'fixed', bottom: 16, left: 16, padding: '8px 12px', background: '#222', borderRadius: 8 }}>{String(toast.msg)}</div>}
    </div>
  );
}

ReactDOM.createRoot(document.getElementById('root')).render(
  <I18nProvider><Harness /></I18nProvider>,
);
