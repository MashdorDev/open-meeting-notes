import { toast } from 'sonner';
import { UpdateInfo } from '@/services/updateService';

// The toast fades; the sidebar keeps a line about the update until it is
// installed, so missing the toast costs nothing.
export function showUpdateNotification(updateInfo: UpdateInfo, downloaded: boolean, onOpen: () => void) {
  toast(`Version ${updateInfo.version} is ${downloaded ? 'ready' : 'available'}`, {
    id: `update-${updateInfo.version}`,
    description: downloaded ? 'Restart the app to install it.' : 'Download it from the update dialog.',
    duration: 15000,
    position: 'bottom-center',
    action: {
      label: 'Update',
      onClick: onOpen,
    },
  });
}
