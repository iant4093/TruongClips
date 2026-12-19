import '../theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { ClipToastApp } from './ClipToastApp';
import '../styles/theme.css';

document.addEventListener('contextmenu', (event) => event.preventDefault());

ReactDOM.createRoot(document.getElementById('toast-root') as HTMLElement).render(
  <React.StrictMode>
    <ClipToastApp />
  </React.StrictMode>,
);
