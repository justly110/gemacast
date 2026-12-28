import { useSettings } from '../../hooks/use-settings';
import { Toggle } from '../shared/Toggle';

export function AutoStartMicrophoneToggle() {
  const { settings, update } = useSettings();

  return (
    <Toggle
      id="setting-auto-start-microphone"
      checked={settings.autoStartMicrophone}
      onChange={(checked) => update({ autoStartMicrophone: checked })}
    />
  );
}
