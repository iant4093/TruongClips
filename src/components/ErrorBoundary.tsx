import React from 'react';

interface ErrorBoundaryState {
  error: Error | null;
}

export class ErrorBoundary extends React.Component<
  { children: React.ReactNode },
  ErrorBoundaryState
> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  render() {
    if (this.state.error) {
      return (
        <div
          style={{
            minHeight: '100vh',
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'center',
            padding: 24,
            background: 'var(--bg-app, #15161b)',
            color: 'var(--text-primary, #f2f4f8)',
          }}
        >
          <div className="card" style={{ maxWidth: 480, width: '100%' }}>
            <div className="card-body stack-md">
              <strong>TruongClips encountered an unexpected UI error</strong>
              <div className="muted mono" style={{ fontSize: 12, wordBreak: 'break-word' }}>
                {this.state.error.message || 'Unknown render error'}
              </div>
              <div className="row" style={{ gap: 8 }}>
                <button
                  type="button"
                  className="button button-primary"
                  onClick={() => this.setState({ error: null })}
                >
                  Recover View
                </button>
                <button
                  type="button"
                  className="button"
                  onClick={() => window.location.reload()}
                >
                  Reload Studio
                </button>
              </div>
            </div>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}
