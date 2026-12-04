import React from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import App from "./App";
import "./styles.css";

const report = (msg: string) => invoke("log_ui_error", { message: msg }).catch(() => {});
window.addEventListener("error", (e) => report(`${e.message}\n${e.error?.stack ?? ""}`));
window.addEventListener("unhandledrejection", (e) => report(`unhandled: ${e.reason?.stack ?? e.reason}`));

/// Shows the error instead of a blank window, and logs it.
class Boundary extends React.Component<{ children: React.ReactNode }, { error: Error | null }> {
  state = { error: null as Error | null };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  componentDidCatch(error: Error, info: React.ErrorInfo) {
    report(`${error.message}\n${error.stack ?? ""}\n${info.componentStack ?? ""}`);
  }
  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div className="crash">
        <h2>Something broke</h2>
        <pre>{this.state.error.message}{"\n"}{this.state.error.stack}</pre>
        <p className="muted">Also written to data/app-ui-errors.log.</p>
        <button onClick={() => { localStorage.clear(); location.reload(); }}>Reset view settings and reload</button>
      </div>
    );
  }
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <Boundary>
      <App />
    </Boundary>
  </React.StrictMode>,
);
