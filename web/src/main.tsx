import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
// Self-hosted Latin subsets only (SIL OFL) — zero external CDN requests
import '@fontsource/inter/latin-400.css';
import '@fontsource/inter/latin-500.css';
import '@fontsource/inter/latin-600.css';
import './glass/style.css';
import './styles/app.css';
import { App } from './App';

const root = document.getElementById('app');
if (root) {
  createRoot(root).render(
    <StrictMode>
      <App />
    </StrictMode>
  );
}
