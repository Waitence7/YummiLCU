import { useEffect, useRef, useState } from "react";

import * as api from "../api/commands";
import { Button, Card } from "../components/ui";
import type { OverlayControlsStatus, OverlayInstallStatus } from "../state/types";

function Key({ children }: { children: string }) {
  return (
    <kbd className="rounded border border-slate-300 bg-white px-1.5 py-0.5 font-mono text-[10px] font-semibold text-slate-700 shadow-sm">
      {children}
    </kbd>
  );
}

function GuideStep({
  number,
  title,
  children,
}: {
  number: number;
  title: string;
  children: React.ReactNode;
}) {
  return (
    <div className="flex gap-3 rounded-lg border border-slate-200 bg-slate-50 px-3 py-3">
      <span className="flex size-6 shrink-0 items-center justify-center rounded-full bg-indigo-600 text-[11px] font-bold text-white">
        {number}
      </span>
      <div className="min-w-0">
        <strong className="block text-[12px] text-slate-900">{title}</strong>
        <div className="mt-1 text-[10px] leading-relaxed text-slate-600">
          {children}
        </div>
      </div>
    </div>
  );
}

export function OverlayTab({ releaseChannel, tutorialResetEnabled = true, onboardingResetEnabled = true, overlayEnabled = true, removalRequested = false }: { releaseChannel: string; tutorialResetEnabled?: boolean; onboardingResetEnabled?: boolean; overlayEnabled?: boolean; removalRequested?: boolean }) {
  const [status, setStatus] = useState<OverlayInstallStatus | null>(null);
  const [loading, setLoading] = useState(true);
  const [installing, setInstalling] = useState(false);
  const [openingGameBar, setOpeningGameBar] = useState(false);
  const [gameBarOpenMessage, setGameBarOpenMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [resettingTutorial, setResettingTutorial] = useState(false);
  const [tutorialResetMessage, setTutorialResetMessage] = useState<string | null>(null);
  const [fullResetting, setFullResetting] = useState(false);
  const [fullResetMessage, setFullResetMessage] = useState<string | null>(null);
  const [controls, setControls] = useState<OverlayControlsStatus | null>(null);
  const [controlsLoading, setControlsLoading] = useState(false);
  const [controlBusy, setControlBusy] = useState(false);
  const [controlMessage, setControlMessage] = useState<string | null>(null);
  // Discard UIA refresh responses after a newer toggle was saved.
  const controlsRequestId = useRef(0);

  const refresh = async () => {
    setLoading(true);
    setError(null);
    try {
      setStatus(await api.getOverlayInstallStatus());
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setLoading(false);
    }
  };

  const refreshControls = async (forceLive = false) => {
    const requestId = ++controlsRequestId.current;
    setControlsLoading(true);
    try {
      const next = await api.getOverlayControlsStatus(forceLive);
      if (controlsRequestId.current === requestId) {
        setControls(next);
        if (forceLive) setControlMessage(next.message ?? 'Game Bar 상태를 새로 확인했습니다.');
      }
    } catch (cause) {
      if (controlsRequestId.current === requestId) {
        setControlMessage('Game Bar 상태 확인 실패 · ' + (cause instanceof Error ? cause.message : String(cause)));
      }
    } finally {
      if (controlsRequestId.current === requestId) setControlsLoading(false);
    }
  };

  const toggleControl = async (control: 'pin' | 'clickThrough', enabled: boolean) => {
    const requestId = ++controlsRequestId.current;
    // A long-running UIA status probe must never block a switch click.
    setControlsLoading(false);
    setControlBusy(true);
    setControlMessage(null);
    try {
      const next = await api.setOverlayControl(control, enabled);
      if (controlsRequestId.current !== requestId) return;
      setControls(next);
      const label = control === 'pin' ? '핀 고정' : '클릭 패스스루';
      setControlMessage(label + ' ' + (enabled ? 'ON' : 'OFF') + ' 설정 저장 완료 · Game Bar 반영 요청 중입니다. 실제 상태는 새로고침으로 확인하세요.');
    } catch (cause) {
      if (controlsRequestId.current !== requestId) return;
      const detail = cause instanceof Error ? cause.message : String(cause);
      setControlMessage('오버레이 설정 변경 실패 · ' + detail);
      void api.reportUiFailure('overlay_control_' + control, cause);
      void refreshControls();
    } finally {
      setControlBusy(false);
    }
  };

  useEffect(() => {
    void refresh();
    void refreshControls();
  }, []);

  const install = async () => {
    setInstalling(true);
    setError(null);
    try {
      setStatus(await api.installOverlay());
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      void api.reportUiFailure("overlay_install_tab", cause);
    } finally {
      setInstalling(false);
    }
  };

  const openGameBar = async () => {
    setOpeningGameBar(true);
    setGameBarOpenMessage(null);
    try {
      await api.openWindowsGameBar();
      setGameBarOpenMessage("Game Bar 앱 실행을 요청했습니다. 화면이 열리지 않으면 진단 로그의 game_bar_app_activation_requested 기록을 확인하세요.");
    } catch (cause) {
      const detail = cause instanceof Error ? cause.message : String(cause);
      setGameBarOpenMessage(`Game Bar 열기 실패 · ${detail}`);
      void api.reportUiFailure("overlay_open_game_bar", cause);
    } finally {
      setOpeningGameBar(false);
    }
  };

  const resetTutorial = async () => {
    setResettingTutorial(true);
    setTutorialResetMessage(null);
    try {
      await api.resetOverlayTutorial();
      setTutorialResetMessage(
        "초기화 요청 완료 · 현재 핀 상태라면 Win+G에서 핀을 한 번 해제하면 1단계부터 다시 시작합니다.",
      );
    } catch (cause) {
      setTutorialResetMessage(
        `초기화 실패 · ${cause instanceof Error ? cause.message : String(cause)}`,
      );
      void api.reportUiFailure("overlay_tutorial_reset", cause);
    } finally {
      setResettingTutorial(false);
    }
  };

  const resetEverything = async () => {
    const confirmed = window.confirm(
      "Discord 인증 세션과 유미지지 오버레이 설치를 모두 초기화합니다.\n\n오버레이 AppX, loopback 예외, updater/state가 제거되고 앱은 미인증 상태로 돌아갑니다. 녹화 파일과 일반 설정은 유지됩니다. 계속할까요?",
    );
    if (!confirmed) return;

    setFullResetting(true);
    setFullResetMessage(null);
    try {
      const next = await api.resetDevelopmentOnboarding();
      setStatus(next);
      setFullResetMessage(
        "완전 초기화 완료 · 앱을 다시 불러와 설치/인증부터 처음 상태로 전환합니다.",
      );
      window.setTimeout(() => window.location.reload(), 700);
    } catch (cause) {
      setFullResetMessage(
        `완전 초기화 실패 · ${cause instanceof Error ? cause.message : String(cause)}`,
      );
      void api.reportUiFailure("overlay_full_onboarding_reset", cause);
    } finally {
      setFullResetting(false);
    }
  };

  const pinEnabled = controls?.pinPreference ?? controls?.pin ?? true;

  const developerToolsVisible = releaseChannel === "beta" || releaseChannel === "dev";

  if (!overlayEnabled) return (
    <Card title="오버레이 안전 정지">
      <p role="status" className="text-xs text-slate-700">클릭 차단 문제를 방지하기 위해 Yummi 오버레이가 중지되었습니다. Agent와 내전 연동 기능은 계속 사용할 수 있습니다.</p>
      {removalRequested && <p className="mt-2 text-xs text-slate-600">오버레이 제거가 권장되었습니다. 제거 여부는 직접 선택할 수 있습니다.</p>}
      <Button variant="danger" disabled={installing} onClick={() => {
        if (!window.confirm("이 PC의 Yummi Game Bar 위젯만 제거할까요? 녹화 파일과 Agent는 유지됩니다.")) return;
        setInstalling(true); setError(null);
        void api.removeDisabledOverlay().then(setStatus).catch(cause => setError(String(cause))).finally(() => setInstalling(false));
      }}>{installing ? "제거 중…" : "Yummi 오버레이 제거"}</Button>
      {status?.installed === false && <p className="text-xs text-slate-600">오버레이 미설치</p>}
      {error && <p role="alert" className="text-xs text-red-600">{error}</p>}
    </Card>
  );


  return (
    <div className="space-y-3">
      <Card
        title="유미지지 오버레이"
        action={
          <Button
            variant="ghost"
            disabled={loading || installing}
            onClick={() => void refresh()}
          >
            새로고침
          </Button>
        }
      >
        <div className="space-y-2.5">
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-slate-200 bg-slate-50 px-3 py-3">
            <div className="min-w-0">
              <strong className="block text-[12px] text-slate-900">
                {loading
                  ? "설치 상태 확인 중…"
                  : !status?.supported
                    ? "이 환경에서는 지원되지 않음"
                    : status.installed
                      ? "오버레이 설치됨"
                      : "오버레이 미설치"}
              </strong>
              <span className="mt-0.5 block text-[10px] text-slate-500">
                {status?.installedVersion
                  ? `AppX ${status.installedVersion} · 자동 업데이트 ${status.updaterReady ? "준비됨" : "복구 필요"}`
                  : "Xbox Game Bar에서 League 위에 표시되는 선택형 오버레이입니다."}
              </span>
            </div>
            <Button
              variant="primary"
              disabled={loading || installing || status?.supported === false}
              onClick={() => void install()}
            >
              {installing
                ? "설치/복구 중…"
                : status?.installed
                  ? "복구/재설치"
                  : "오버레이 설치"}
            </Button>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="default"
              disabled={openingGameBar || status?.supported === false}
              onClick={() => void openGameBar()}
            >
              {openingGameBar ? "Game Bar 실행 요청 중…" : "Xbox Game Bar 열기"}
            </Button>
            <span className="text-[10px] text-slate-500">Win+G 대신 시스템 Game Bar를 엽니다. 처음에는 위젯 메뉴에서 유미지지를 선택하세요.</span>
          </div>
          {gameBarOpenMessage && <p role="status" className="text-[10px] text-slate-600">{gameBarOpenMessage}</p>}
          <p className="text-[10px] leading-relaxed text-slate-500">
            최신 서명 manifest와 SHA256을 검증한 뒤 자동 설치합니다. 최초 설치가
            완료되면 Xbox Game Bar와 유미지지 위젯을 자동으로 열도록 요청합니다.
            복구/재설치 때는 자동으로 열지 않습니다. 인증서와 localhost 예외 등록을
            위해 최초 설치 중 Windows UAC 승인이 필요할 수 있습니다.
          </p>
          {error && <p className="text-[10px] text-rose-600">{error}</p>}
        </div>
      </Card>

      <Card
        title="핀 고정 · 클릭 패스스루"
        action={
          <Button variant="ghost" disabled={controlsLoading} onClick={() => void refreshControls(true)}>
            {controlsLoading ? "확인 중…" : "상태 새로고침"}
          </Button>
        }
      >
        <div className="space-y-2.5">
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-slate-200 bg-slate-50 px-3 py-3">
            <div className="min-w-0">
              <strong className="block text-xs text-slate-900">핀 고정</strong>
              <p className="mt-1 text-[10px] text-slate-500">ON: Game Bar를 닫아도 게임 화면에 표시 · OFF: 고정 해제</p>
              <p className="mt-1 text-[10px] text-slate-500">
                상태: {controls?.pin == null ? '확인되지 않음' : controls.pin ? '고정됨' : '고정 해제됨'} {controls?.pinSource === 'widget_last_report' ? '(위젯 마지막 보고)' : ''}
              </p>
            </div>
            <Button
              role="switch"
              aria-label="유미지지 오버레이 핀 고정"
              aria-checked={pinEnabled}
              variant={pinEnabled ? 'primary' : 'default'}
              disabled={controlBusy || controls?.supported === false}
              onClick={() => void toggleControl('pin', !pinEnabled)}
            >
              {pinEnabled ? '핀 고정 ON' : '핀 고정 OFF'}
            </Button>
          </div>
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-slate-200 bg-slate-50 px-3 py-3">
            <div className="min-w-0">
              <strong className="block text-xs text-slate-900">클릭 패스스루</strong>
              <p className="mt-1 text-[10px] text-slate-500">항상 ON · 클릭은 게임으로 통과하며 별도 입력 영역만 Agent가 처리합니다.</p>
              <p className="mt-1 text-[10px] text-slate-500">
                상태: {controls?.clickThrough == null ? '확인되지 않음' : controls.clickThrough ? '통과 켜짐' : '통과 꺼짐'} {controls?.clickThroughSource === 'widget_last_report' ? '(위젯 마지막 보고)' : ''}
              </p>
            </div>
            <span className="rounded-lg border border-indigo-200 bg-indigo-50 px-3 py-2 text-xs font-semibold text-indigo-800">
              패스스루 항상 ON
            </span>
          </div>
          <p className="text-[10px] leading-relaxed text-slate-500">
            핀 ON/OFF는 개별 제어할 수 있습니다. 클릭 패스스루는 항상 ON으로 복원되며, Game Bar가 버튼을 숨겼을 때는 앱 활성화 후 재시도합니다. 호스트에서 상태를 확인할 수 없으면 Win+G를 열고 새로고침해 주세요.
          </p>
          {controls?.message && <p className="text-[10px] text-amber-700">{controls.message}</p>}
          {controlMessage && <p role="status" className="text-[10px] text-indigo-700">{controlMessage}</p>}
        </div>
      </Card>

      <Card title="Win+G 사용 가이드">
        <div className="space-y-2">
          <GuideStep number={1} title="Xbox Game Bar 열기">
            게임 안에서 <Key>Win</Key> <span className="px-0.5">+</span>{" "}
            <Key>G</Key> 를 누릅니다. 처음 설치 직후라면 한 번 닫았다가 다시
            열면 새 위젯이 확실하게 로드됩니다.
          </GuideStep>
          <GuideStep number={2} title="유미지지 오버레이 열기">
            Game Bar 상단의 <strong>위젯 메뉴</strong>를 열고{" "}
            <strong>유미지지 오버레이</strong>를 선택합니다.
          </GuideStep>
          <GuideStep number={3} title="게임 중에도 보이게 고정">
            오버레이 위젯의 <strong>핀</strong>을 눌러 고정합니다. Game Bar를
            닫아도 핀으로 고정한 오버레이는 게임 위에 남습니다.
          </GuideStep>
          <GuideStep number={4} title="위치와 크기 맞추기">
            <Key>Win</Key> <span className="px-0.5">+</span> <Key>G</Key>{" "}
            상태에서 원하는 위치로 옮기고 크기를 조절합니다. 유튜브·Discord 채팅
            등 각 패널도 오버레이 설정에 맞춰 배치할 수 있습니다.
          </GuideStep>
        </div>
      </Card>

      {developerToolsVisible && (tutorialResetEnabled || onboardingResetEnabled) && (
        <Card title="개발 도구">
          {tutorialResetEnabled && <>
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-amber-200 bg-amber-50 px-3 py-3">
            <div className="min-w-0">
              <strong className="block text-[11px] text-amber-900">튜토리얼 상태 초기화</strong>
              <span className="mt-0.5 block text-[10px] leading-relaxed text-amber-700">
                핀/조작 튜토리얼 완료 상태를 지웁니다. 현재 핀 상태라면 Win+G에서 핀을 한 번 해제한 뒤 다시 진행하세요.
              </span>
            </div>
            <Button
              variant="default"
              disabled={resettingTutorial}
              onClick={() => void resetTutorial()}
            >
              {resettingTutorial ? "초기화 중…" : "튜토리얼 초기화"}
            </Button>
          </div>
          {tutorialResetMessage && (
            <p className="mt-2 text-[10px] text-slate-600">{tutorialResetMessage}</p>
          )}

          </>}
          {onboardingResetEnabled && <>
          <div className="mt-3 flex flex-wrap items-center justify-between gap-3 rounded-lg border border-rose-200 bg-rose-50 px-3 py-3">
            <div className="min-w-0">
              <strong className="block text-[11px] text-rose-900">설치부터 완전 처음으로</strong>
              <span className="mt-0.5 block text-[10px] leading-relaxed text-rose-700">
                Discord 인증 세션을 폐기하고 오버레이 AppX, localhost 예외, updater/state를 제거합니다. 녹화 파일과 일반 설정은 유지합니다.
              </span>
            </div>
            <Button
              variant="danger"
              disabled={fullResetting || resettingTutorial}
              onClick={() => void resetEverything()}
            >
              {fullResetting ? "완전 초기화 중…" : "완전 온보딩 초기화"}
            </Button>
          </div>
          {fullResetMessage && (
            <p className="mt-2 text-[10px] text-slate-600">{fullResetMessage}</p>
          )}
          </>}
        </Card>
      )}

      <Card title="오버레이가 안 보일 때">
        <div className="grid gap-2 text-[10px] leading-relaxed text-slate-600 sm:grid-cols-2">
          <div className="rounded-lg border border-slate-200 bg-slate-50 px-3 py-2">
            <strong className="block text-[11px] text-slate-800">
              Win+G 자체가 안 열림
            </strong>
            Windows 설정에서 Xbox Game Bar가 활성화되어 있는지 확인하세요.
          </div>
          <div className="rounded-lg border border-slate-200 bg-slate-50 px-3 py-2">
            <strong className="block text-[11px] text-slate-800">
              위젯 목록에 없음
            </strong>
            위의 설치 상태를 새로고침하고, 필요하면 <strong>복구/재설치</strong>
            를 실행한 뒤 Game Bar를 다시 여세요.
          </div>
          <div className="rounded-lg border border-slate-200 bg-slate-50 px-3 py-2">
            <strong className="block text-[11px] text-slate-800">
              게임 중 사라짐
            </strong>
            Game Bar를 열어 오버레이 위젯의 핀이 켜져 있는지 확인하세요.
          </div>
          <div className="rounded-lg border border-slate-200 bg-slate-50 px-3 py-2">
            <strong className="block text-[11px] text-slate-800">
              연결 실패/내용이 비어 있음
            </strong>
            유미지지 데스크톱을 실행한 상태인지 확인하고, 계속되면 로그 탭의
            진단 정보를 확인하세요.
          </div>
        </div>
      </Card>
    </div>
  );
}
