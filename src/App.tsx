// One bundle, three windows: each Tauri window renders the view matching its label.
import { getCurrentWindow } from "@tauri-apps/api/window";
import { ImportReview } from "./components/ImportReview";
import { QuickCapture } from "./components/QuickCapture";
import { TrayPanel } from "./components/TrayPanel";

export default function App() {
  switch (getCurrentWindow().label) {
    case "quick-capture":
      return <QuickCapture />;
    case "import":
      return <ImportReview />;
    default:
      return <TrayPanel />;
  }
}
