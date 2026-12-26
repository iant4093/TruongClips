import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import './styles/theme.css';
import './styles/app.css';
import './styles/capture.css';
import './styles/framing.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import App from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './blockPrint';

installMotion();
installAppShell({ appName: 'TruongClips', main: true });

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </React.StrictMode>,
);
