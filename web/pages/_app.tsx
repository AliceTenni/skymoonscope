import type { AppProps } from "next/app";
import { useEffect, useState } from "react";
import "../styles/globals.css";
import { ThemeProvider } from "../components/themeToggle";
import { NetworkProvider } from "../context/NetworkContext";
import { WalletProvider } from "../context/WalletContext";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { GlobalSearchModal } from "../components/GlobalSearchModal";
import { OfflineBanner } from "../components/OfflineBanner";
import { Toast } from "../components/Toast";
import { simulationQueueManager } from "../lib/requestQueue";

function QueueRestoreNotice() {
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    const restoredCount = simulationQueueManager.restorePending();
    if (restoredCount > 0) {
      setMessage(
        `Restored ${restoredCount} pending simulation${restoredCount === 1 ? '' : 's'} after reload.`,
      );
    }
  }, []);

  if (!message) return null;
  return <Toast message={message} type="info" onClose={() => setMessage(null)} />;
}

export default function App({ Component, pageProps }: AppProps) {
  return (
    <ErrorBoundary>
      <ThemeProvider defaultTheme="dark">
        <NetworkProvider>
          <WalletProvider>
            <OfflineBanner />
            <QueueRestoreNotice />
            <Component {...pageProps} />
            {/* Mounted app-wide so the search shortcut (Ctrl+K / Cmd+K) works on every page. */}
            <GlobalSearchModal />
          </WalletProvider>
        </NetworkProvider>
      </ThemeProvider>
    </ErrorBoundary>
  );
}
