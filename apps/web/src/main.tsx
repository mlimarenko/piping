import { createRoot } from "react-dom/client";
import App from "./app/App.tsx";
import { initTelemetry } from "./shared/lib/telemetry";
import { initI18n, preloadFallbackLanguage } from "./shared/i18n/index";
import "./index.css";

// The active translation dictionary is a lazy chunk. Mounting before it lands
// would paint raw translation keys, so the first render waits for it — then the
// other dictionary warms in the background as the `fallbackLng` source.
await initI18n();
createRoot(document.getElementById("root")!).render(<App />);
preloadFallbackLanguage();
// Policy loads independently of the application render.
initTelemetry();
