import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { applyDensity, applyTheme, readDensity, readTheme, startGlass } from "@/stores/uiStore";
import "./styles/globals.css";

// Apply theme and transparency BEFORE first render, or light users see a dark frame; also corrects
// the
// dark boot default (see `lib.rs`).
applyTheme(readTheme());
// Before the first paint for the same reason: the attribute drives row
// padding, so applying it later makes the list re-flow on every launch.
applyDensity(readDensity());

// Suppress WKWebView's developer context menu, except over editable fields.
document.addEventListener("contextmenu", (e) => {
  const el = e.target as HTMLElement | null;
  const editable =
    el?.closest("input, textarea, [contenteditable='true']") != null;
  if (!editable) e.preventDefault();
});

// `dragDropEnabled: false` is needed for HTML5 drag-and-drop, but then WebKit would NAVIGATE to a
// file dropped from Finder,
// so block that here for "Files" drags only.
// Document-level and non-capturing, so inner handlers run first.
const isFileDrag = (e: DragEvent) =>
  Array.from(e.dataTransfer?.types ?? []).includes("Files");
document.addEventListener("dragover", (e) => {
  if (isFileDrag(e)) e.preventDefault();
});
document.addEventListener("drop", (e) => {
  if (isFileDrag(e)) e.preventDefault();
});

// `?mock` swaps in the design-exploration page (src/mocks/) — lazy, so the
// chunk never loads in a normal launch.
const RedesignMock = React.lazy(() => import("./mocks/RedesignMock"));
const ExecutionContextMock = React.lazy(
  () => import("./mocks/ExecutionContextMock")
);
const ExecutionPanelMock = React.lazy(
  () => import("./mocks/ExecutionPanelMock")
);
const LaunchConsoleMock = React.lazy(() => import("./mocks/LaunchConsoleMock"));
const IosNavMock = React.lazy(() => import("./mocks/IosNavMock"));
const DetailDisclosureMock = React.lazy(
  () => import("./mocks/DetailDisclosureMock")
);
const BelowNotesMock = React.lazy(() => import("./mocks/BelowNotesMock"));
const searchParams = new URLSearchParams(window.location.search);
const isMock = searchParams.has("mock");
const mockName = searchParams.get("mock");
const MockPage =
  mockName === "execution"
    ? ExecutionContextMock
    : mockName === "execution-panel"
      ? ExecutionPanelMock
      : mockName === "launch"
        ? LaunchConsoleMock
        : mockName === "ios-nav"
          ? IosNavMock
          : mockName === "disclosure"
            ? DetailDisclosureMock
            : mockName === "below-notes"
              ? BelowNotesMock
              : RedesignMock;

// Window boots opaque; enable glass after two frames, since one often fires before the first
// composite.
requestAnimationFrame(() => requestAnimationFrame(startGlass));

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {isMock ? (
      <React.Suspense fallback={null}>
        <MockPage />
      </React.Suspense>
    ) : (
      <App />
    )}
  </React.StrictMode>
);
