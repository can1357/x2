import React, {
  useState,
  useReducer,
  useMemo,
  useRef,
  useContext,
  createContext,
} from "react";
import Kanban from "./kanban.sui";
import TsCounter from "./ts_counter.sui";
import StatusPill from "./status_pill.sui";

const ThemeCtx = createContext("dark");

type Row = { id: string; label: string; score: number };

function benchReducer(state: Row[], action: string): Row[] {
  if (action === "reverse") {
    return [...state].reverse();
  }
  if (action === "rotate") {
    if (state.length <= 1) return state;
    return [...state.slice(1), state[0]];
  }
  if (action === "boost") {
    return state.map((r) => ({ ...r, score: r.score + 10 }));
  }
  return state;
}

function ReactLabPanel() {
  const theme = useContext(ThemeCtx);
  const renderCount = useRef<number>(0);
  renderCount.current = renderCount.current + 1;

  const [rows, dispatch] = useReducer(benchReducer, [
    { id: "r1", label: "x2 Bytecode Pub/Sub (__sui_mask__)", score: 100 },
    { id: "r2", label: "LIS O(n log n) Keyed Reconciler", score: 95 },
    { id: "r3", label: "React .tsx Hooks + Context Shim", score: 90 },
    { id: "r4", label: "Bidirectional .sui <-> .tsx Nesting", score: 88 },
  ]);
  const [note, setNote] = useState<string>("React controlled input in WASM!");

  const totalScore = useMemo(
    () => rows.reduce((sum, r) => sum + r.score, 0),
    [rows],
  );

  return (
    <div className="lab-card" data-theme={theme}>
      <div className="lab-header">
        <div>
          <h3>React .tsx Component + Nested Python .sui Pills</h3>
          <p className="muted">
            Theme from React Context: <strong>{theme}</strong> · Renders:{" "}
            <strong>{renderCount.current}</strong> · Memoized total score:{" "}
            <strong>{totalScore}</strong>
          </p>
        </div>
        <div className="pill-row">
          <StatusPill label="Python .sui inside TSX" tone="ok" />
          <StatusPill label={`theme=${theme}`} tone="info" />
        </div>
      </div>

      <div className="lab-controls">
        <button className="btn primary" onClick={() => dispatch("reverse")}>
          Reverse (LIS + FLIP)
        </button>
        <button className="btn" onClick={() => dispatch("rotate")}>
          Rotate Top → Bottom
        </button>
        <button className="btn" onClick={() => dispatch("boost")}>
          +10 All Scores
        </button>
      </div>

      <div className="lab-input-row">
        <input
          className="kb-input"
          value={note}
          onChange={(val: string) => setNote(val)}
        />
        <span className="muted">Echo: {note}</span>
      </div>

      <ul className="lab-list">
        {rows.map((row) => (
          <li key={row.id} className="lab-item" x2:flip={{ ms: 200 }}>
            <span>{row.label}</span>
            <span className="score">{row.score}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

export default function App() {
  const [tab, setTab] = useState<string>("kanban");
  const [theme, setTheme] = useState<string>("dark");

  const nextTheme = theme === "dark" ? "light" : "dark";

  return (
    <ThemeCtx.Provider value={theme}>
      <div className={`shell theme-${theme}`}>
        <header className="topbar">
          <div className="brand">
            <span className="logo">x2.ui</span>
            <span className="subtitle">.sui (Python 3.15 + TS) &amp; React .tsx on WASM</span>
          </div>
          <div className="topbar-actions">
            <StatusPill label="WASM DomHost Live" tone="ok" />
            <button
              className="btn"
              onClick={() => setTheme(nextTheme)}
            >
              Switch to {nextTheme}
            </button>
          </div>
        </header>

        <nav className="tabs">
          <button
            className={tab === "kanban" ? "tab active" : "tab"}
            onClick={() => setTab("kanban")}
          >
            1. Python .sui Kanban
          </button>
          <button
            className={tab === "ts" ? "tab active" : "tab"}
            onClick={() => setTab("ts")}
          >
            2. TypeScript .sui + Hot Reload
          </button>
          <button
            className={tab === "tsx" ? "tab active" : "tab"}
            onClick={() => setTab("tsx")}
          >
            3. React .tsx Lab
          </button>
        </nav>

        <main className="stage">
          {tab === "kanban" ? <Kanban /> : null}
          {tab === "ts" ? <TsCounter /> : null}
          {tab === "tsx" ? <ReactLabPanel /> : null}
        </main>
      </div>
    </ThemeCtx.Provider>
  );
}
