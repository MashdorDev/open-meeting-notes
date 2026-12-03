import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { Button } from './ui/button';
import { Input } from './ui/input';
import { Label } from './ui/label';
import { useSidebar } from './Sidebar/SidebarProvider';

interface SyncConfig {
  server_url: string;
  token: string;
}

interface SyncStatus {
  last_sync: number | null;
  last_pulled: number;
  last_pushed: number;
  last_error: string | null;
  running: boolean;
}

interface HiddenMeeting {
  id: string;
  title: string;
  created_at: string;
  deleted_at: number;
}

const TRASH_DAYS = 30;

const changes = (n: number) => (n === 1 ? '1 change' : `${n} changes`);

/**
 * The sync server this machine sends its meetings to. Any server running
 * omn-sync works; the device token comes from `omn-sync token add`.
 */
export function SyncSettings() {
  const [config, setConfig] = useState<SyncConfig>({ server_url: '', token: '' });
  const [saved, setSaved] = useState<SyncConfig>({ server_url: '', token: '' });
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [hidden, setHidden] = useState<HiddenMeeting[]>([]);
  const { refetchMeetings } = useSidebar();

  const refreshHidden = () => invoke<HiddenMeeting[]>('list_hidden_meetings').then(setHidden).catch(() => setHidden([]));

  const refreshStatus = () => invoke<SyncStatus>('get_sync_status').then(setStatus).catch(() => setStatus(null));

  useEffect(() => {
    invoke<SyncConfig>('get_sync_config')
      .then((c) => {
        setConfig(c);
        setSaved(c);
      })
      .catch((error) => toast.error('Could not read sync settings', { description: String(error) }));
    refreshStatus();
    refreshHidden();
    // The 10-minute sync runs in the background; keep its result current.
    const timer = setInterval(refreshStatus, 3000);
    return () => clearInterval(timer);
  }, []);

  const save = async () => {
    setBusy(true);
    try {
      await invoke('set_sync_config', { serverUrl: config.server_url, token: config.token });
      setSaved(config);
      refreshStatus();
      toast.success(config.server_url ? 'Sync server saved' : 'Sync turned off');
    } catch (error) {
      toast.error('Sync server not saved', { description: String(error) });
    } finally {
      setBusy(false);
    }
  };

  const syncNow = async () => {
    setBusy(true);
    try {
      const counts = await invoke<{ pulled: number; pushed: number }>('sync_now');
      toast.success(`Received ${changes(counts.pulled)}, sent ${changes(counts.pushed)}`);
      refreshHidden();
    } catch (error) {
      toast.error('Sync failed', { description: String(error) });
    } finally {
      setBusy(false);
      refreshStatus();
    }
  };

  const restore = async (meeting: HiddenMeeting) => {
    setBusy(true);
    try {
      await invoke('restore_hidden_meeting', { meetingId: meeting.id });
      await refetchMeetings();
      refreshHidden();
      toast.success(`Restored "${meeting.title || 'Untitled meeting'}"`, {
        description: 'Your other machines get it back after the next sync.',
      });
    } catch (error) {
      toast.error('Not restored', { description: String(error) });
    } finally {
      setBusy(false);
    }
  };

  // A background sync can remove a hidden meeting or bring it back.
  useEffect(() => {
    refreshHidden();
  }, [status?.last_sync]);

  const running = busy || !!status?.running;
  const dirty = config.server_url !== saved.server_url || config.token !== saved.token;

  return (
    <div className="space-y-4 py-6">
      <div>
        <Label className="block text-sm font-medium text-gray-700 mb-1">Sync server</Label>
        <p className="mx-1 mb-2 text-xs text-gray-500">
          Meetings recorded here go to this server, and meetings from your other machines come back from it. Leave empty to keep
          everything on this machine.
        </p>
        <div className="mx-1 space-y-2 max-w-xl">
          <Input
            value={config.server_url}
            placeholder="https://sync.example.com"
            aria-label="Sync server address"
            onChange={(e) => setConfig({ ...config, server_url: e.target.value })}
          />
          <Input
            type="password"
            value={config.token}
            placeholder="Device token"
            aria-label="Device token"
            onChange={(e) => setConfig({ ...config, token: e.target.value })}
          />
          <div className="flex gap-2">
            <Button size="sm" onClick={save} disabled={running || !dirty}>
              Save
            </Button>
            <Button size="sm" variant="outline" onClick={syncNow} disabled={running || dirty || !saved.server_url}>
              {running ? 'Syncing…' : 'Sync now'}
            </Button>
          </div>
        </div>
      </div>
      {saved.server_url && status && (
        <p className="mx-1 text-xs text-gray-500">
          {status.last_error
            ? <span className="text-red-600">Last sync failed: {status.last_error}</span>
            : status.last_sync
              ? `Last synced ${new Date(status.last_sync).toLocaleString()}: received ${changes(status.last_pulled)}, sent ${changes(status.last_pushed)}.`
              : 'Not synced yet. It runs every 10 minutes, or now with Sync now.'}
        </p>
      )}
      {hidden.length > 0 && (
        <div className="mx-1 max-w-xl">
          <Label className="block text-sm font-medium text-gray-700 mb-1">Deleted on another machine</Label>
          <p className="mb-2 text-xs text-gray-500">
            Hidden here, and removed by the first sync {TRASH_DAYS} days after they were deleted. Restore one to keep it on every
            machine.
          </p>
          <ul className="divide-y divide-gray-100 rounded-md border border-gray-200">
            {hidden.map((m) => {
              const daysLeft = Math.max(0, Math.ceil((m.deleted_at + TRASH_DAYS * 86_400_000 - Date.now()) / 86_400_000));
              return (
                <li key={m.id} className="flex items-center justify-between gap-3 px-3 py-2">
                  <div className="min-w-0">
                    <p className="truncate text-sm text-gray-800">{m.title || 'Untitled meeting'}</p>
                    <p className="text-xs text-gray-500">
                      {m.created_at ? `${new Date(m.created_at).toLocaleDateString()} · ` : ''}
                      {!saved.server_url
                        ? 'kept while sync is off'
                        : daysLeft === 0
                          ? 'removed at the next sync'
                          : `removed in ${daysLeft === 1 ? '1 day' : `${daysLeft} days`}`}
                    </p>
                  </div>
                  <Button size="sm" variant="outline" onClick={() => restore(m)} disabled={running}>
                    Restore
                  </Button>
                </li>
              );
            })}
          </ul>
        </div>
      )}
    </div>
  );
}
