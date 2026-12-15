import { render } from 'preact';
// Self-hosted Latin subsets only (SIL OFL) — zero external CDN requests
import '@fontsource/inter/latin-400.css';
import '@fontsource/inter/latin-500.css';
import '@fontsource/inter/latin-600.css';
import '@fontsource/jetbrains-mono/latin-400.css';
import '@fontsource/jetbrains-mono/latin-500.css';
import './styles/tokens.css';
import './styles/motion.css';
import './styles/app.css';
import './styles/rich.css';
import './styles/controls.css';
import { App } from './App';

render(<App />, document.getElementById('app'));
