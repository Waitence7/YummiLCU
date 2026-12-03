import { useState } from 'react';
import * as api from '../api/commands';
import { ReminderTitleBar } from './TitleBar';

export function LoginReminder() {
  const [neverShowAgain, setNeverShowAgain] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(false);

  const finish = async (action: "login" | "later" | "close") => {
    if (busy) return;
    setBusy(true);
    setError(false);
    try {
      await api.dismissLoginReminder(action, neverShowAgain);
    } catch (reason) {
      setBusy(false);
      setError(true);
      void api.reportWindowFailure('login_reminder_action', reason);
    }
  };

  return (
    <div className="yummi-window-surface relative flex h-full flex-col overflow-hidden bg-white text-slate-800">
      <ReminderTitleBar onClose={() => void finish("close")} disabled={busy} />
      <main className="flex min-h-0 flex-1 flex-col bg-slate-50 px-4 py-3">
        <div className="flex items-start gap-3">
          <div className="relative grid size-11 shrink-0 place-items-center rounded-xl bg-[#5865f2] text-white" aria-hidden="true">
            <svg viewBox="0 0 24 24" className="size-6" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round"><path d="M10 17l5-5-5-5M15 12H3m11-8h5a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-5"/></svg>
            <span className="absolute -bottom-1 -right-1 grid size-5 place-items-center rounded-full border-2 border-slate-50 bg-amber-400 text-xs font-bold text-slate-900">!</span>
          </div>
          <div className="min-w-0 flex-1">
            <h1 className="text-[16px] font-semibold tracking-tight text-slate-900">Discord 로그인이 필요합니다</h1>
            <p className="mt-1 text-[12px] leading-[1.55] text-slate-600">기존 로그인 세션이 연결되지 않았습니다. 내전 기록 및 자동 연동 기능을 계속 사용하려면 다시 로그인해 주세요.</p>
          </div>
        </div>
        <div className="mt-auto">
          {error && <p role="alert" className="mb-1 text-[11px] text-rose-600">처리하지 못했습니다. 다시 시도해 주세요.</p>}
          <label className="mb-3 flex w-fit cursor-pointer items-center gap-2 text-[12px] text-slate-600">
            <input type="checkbox" className="size-4 accent-indigo-600" checked={neverShowAgain} disabled={busy} onChange={(event) => setNeverShowAgain(event.target.checked)} />
            다시 보지 않기
          </label>
          <div className="grid grid-cols-2 gap-2">
            <button type="button" disabled={busy} onClick={() => void finish("later")} className="rounded-lg border border-slate-300 bg-white px-3 py-2 text-[13px] font-semibold text-slate-700 transition hover:bg-slate-100 disabled:opacity-50">나중에</button>
            <button type="button" disabled={busy} onClick={() => void finish("login")} className="rounded-lg bg-[#5865f2] px-3 py-2 text-[13px] font-semibold text-white transition hover:bg-[#4752c4] disabled:opacity-50">Discord 로그인</button>
          </div>
        </div>
      </main>
    </div>
  );
}
