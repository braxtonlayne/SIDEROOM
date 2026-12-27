import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { RouterProvider } from '@tanstack/react-router';
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { LiveRegions } from '../a11y/announcer';
import { AppUiStrings } from '../components/AppUiStrings';
import { CatalogGate } from '../i18n/CatalogGate';
import { initLocale } from '../i18n';
import { PwaHost } from '../pwa/PwaHost';
import { registerServiceWorker } from '../pwa/register';
import { ReportDialog } from '../moderation/ReportDialog';
import { ReportsFlagSync } from '../moderation/reports';
import { ShowroomBanner } from '../showroom/ShowroomBanner';
import { TestDeploymentNotice } from '../testdeploy/TestDeploymentNotice';
import { MiniPlayerMount } from '../cinema/player/MiniPlayerMount';
import { IncomingCallOverlay } from '../lounge/voice/IncomingCall';
import { VoiceBridge } from '../lounge/voice/VoiceBridge';
import { guardFileDrops } from '../lounge/fileDropGuard';
import { createAppRouter } from '../router';
import { CrashBoundary, currentRouteName, installCrashTelemetry } from '../crash';
import { setUnauthorizedHandler } from '../api/client';
import { exitToLogin } from '../lib/enterApp';
import { pushOwner } from '../pwa/pushLocal';
import { purgeOnSignOut } from '../pwa/signOutPurge';
import { forgetSection } from '../state/session';
import '../styles/fonts.css';
import '../styles/tokens.css';
import '../styles/a11y.css';

const queryClient = new QueryClient();

// A session that ended while the app was open (expired, revoked elsewhere): leave with a document navigation into
// the sign-in surface, never a router transition (D-385). A 401 may also come from one endpoint refusing one
// request, so the exit first asks who the session says we are; only when that says "nobody" do we leave.
let leaving = false;
setUnauthorizedHandler(() => {
  if (leaving) return;
  void fetch('/api/v1/users/@me', { credentials: 'include' })
    .then(async (res) => {
      if (res.status !== 401 || leaving) return;
      leaving = true;
      forgetSection(); // FU-16: a session that ends without a sign-out forgets its last section too
      // SEC-ENT-002 / SEC-AUD-002 / SEC-AUD-039: a session revoked elsewhere leaves nothing signed-in behind, just
      // like a sign-out: the app caches (the service worker only purges on a 401 it sees itself; the gateway's
      // 4004 is not one), the shared files and the Library offline chapters. Imported statically: once the
      // session is gone, /app/ files answer 401, so a chunk loaded at this moment could not arrive.
      await purgeOnSignOut();
      exitToLogin();
    })
    .catch(() => undefined);
});
const router = createAppRouter();

// WEBMSG-16: a file dropped outside a drop zone must not open in the browser and leave the app.
guardFileDrops();

// OPS-CRASH-001: unhandled errors and rejections (WASM and WebGPU panics arrive as one of the two) become allow-listed
// crash reports, with the route NAME and the last 60 ticks. Only this gated bundle installs it (D-385).
installCrashTelemetry({ routeName: () => currentRouteName(router) });

// Restore the saved language, then paint at once from the core catalog (entrance, a11y, pwa). The rest of
// the catalog loads in parallel; every non-entrance route and overlay waits behind CatalogGate, so a
// message key is never shown. Failures fall back to English.
void initLocale().finally(() => {
  createRoot(document.getElementById('root')!).render(
    <StrictMode>
      <CrashBoundary>
        <QueryClientProvider client={queryClient}>
          <AppUiStrings>
            <RouterProvider router={router} />
            <PwaHost />
            <LiveRegions />
            <ReportsFlagSync />
            <CatalogGate>
              <ReportDialog />
              <ShowroomBanner />
              <TestDeploymentNotice />
              {/* Outside the router so a voice call survives leaving the Lounge (VOX-CLI-010). */}
              <VoiceBridge />
              <IncomingCallOverlay />
              {/* Same reason: the Cinema mini player keeps playing across routes (CIN-PLY-011). */}
              <MiniPlayerMount history={router.history} />
            </CatalogGate>
          </AppUiStrings>
        </QueryClientProvider>
      </CrashBoundary>
    </StrictMode>,
  );
  registerServiceWorker();
  // D-1060: the server's push row ends with the session, so a device with notifications on registers again.
  if (pushOwner()) void import('../pwa/push').then((m) => m.restorePush()).catch(() => undefined);
});
