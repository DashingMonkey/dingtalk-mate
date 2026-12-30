import './bridge';
import React from 'react';
import ReactDOM from 'react-dom/client';
import App from './App';
import { ensureInteractionTracker } from './motion';
import './styles.css';
import './app.css';

ensureInteractionTracker();

class Boundary extends React.Component<{ children: React.ReactNode }, { error: string }> {
  state = { error: '' };
  static getDerivedStateFromError(error: Error) {
    return { error: error?.message || String(error) || '未知界面错误' };
  }
  render() {
    if (this.state.error) {
      return (
        <div className="fatal">
          <h1>界面出错了</h1>
          <p>{this.state.error}</p>
          <button type="button" className="btn primary" onClick={() => location.reload()}>
            重新载入
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

ReactDOM.createRoot(document.getElementById('root')!).render(
  <Boundary>
    <App />
  </Boundary>,
);
