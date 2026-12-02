import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { Button } from './ui/button';
import { Input } from './ui/input';
import { Label } from './ui/label';

interface SyncConfig {
  server_url: string;
  token: string;
}

interface SyncStatus {
  last_sync: number | null;
  last_pushed: number;
  last_error: string | null;
  running: boolean;
}

/**
 * The sync server this machine sends its meetings to. Any server running
 * omn-sync works; the device token comes from `omn-sync token add`.
 */
export function SyncSettings() {
  const [config, setConfig] = useState<SyncConfig>({ server_url: '', token: '' });
  const [saved, setSaved] = useState<SyncConfig>({ server_url: '', token: '' });
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [busy, setBusy] = useState(false);

  const refreshStatus = () => invoke<SyncStatus>('get_sync_status').then(setStatus).catch(() => setStatus(null));

  useEffect(() => {
    invoke<SyncConfig>('get_sync_config')
      .then((c) => {
        setConfig(c);
        setSaved(c);
      })
      .catch((error) => toast.error('Could not read sync settings', { description: String(error) }));
    refreshStatus();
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
      const pushed = await invoke<number>('sync_now');
      toast.success(pushed === 1 ? 'Sent 1 change' : `Sent ${pushed} changes`);
    } catch (error) {
      toast.error('Sync failed', { description: String(error) });
    } finally {
      setBusy(false);
      refreshStatus();
    }
  };

  const running = busy || !!status?.running;
  const dirty = config.server_url !== saved.server_url || config.token !== saved.token;

  return (
    <div className="space-y-4 py-6">
      <div>
        <Label className="block text-sm font-medium text-gray-700 mb-1">Sync server</Label>
        <p className="mx-1 mb-2 text-xs text-gray-500">
          Meetings recorded here are sent to this server, so your other machines can get them. Leave empty to keep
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
              ? `Last synced ${new Date(status.last_sync).toLocaleString()}, ${status.last_pushed} changes sent.`
              : 'Not synced yet. It runs every 10 minutes, or now with Sync now.'}
        </p>
      )}
    </div>
  );
}
