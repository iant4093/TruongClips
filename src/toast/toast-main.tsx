import '../theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { ClipToastApp } from './ClipToastApp';
import '../styles/theme.css';
import '../styles/app.css';
import '../styles/motion.css';
import { installMotion } from '../lib/motion';
import { installAppShell } from '../lib/appShell';

installMotion();
installAppShell({ appName: 'TruongClips' });

document.addEventListener('contextmenu', (event) => event.preventDefault());

ReactDOM.createRoot(document.getElementById('toast-root') as HTMLElement).render(
  <React.StrictMode>
    <ClipToastApp />
  </React.StrictMode>,
);
