import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import './styles/theme.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import App from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './blockPrint';

installMotion();

// Keep the web view's own right-click menu (Reload, Back, Print) out of the app.
// Text boxes keep theirs for copy and paste.
document.addEventListener('contextmenu', (event) => {
  const target = event.target instanceof Element ? event.target : null;
  if (target?.closest('input, textarea, [contenteditable="true"]')) return;
  event.preventDefault();
});

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </React.StrictMode>,
);
