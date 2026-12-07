// One bundle, two windows: each Tauri window renders the view matching its label.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { QuickCapture } from "./components/QuickCapture";
import { TrayPanel } from "./components/TrayPanel";

export default function App() {
  const label = getCurrentWindow().label;
  return label === "quick-capture" ? <QuickCapture /> : <TrayPanel />;
}
