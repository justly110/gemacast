import { describe, it, expect, beforeEach } from 'bun:test';
import { fireEvent, render, screen, cleanup, waitFor } from '@testing-library/react';
import { useAppStore } from '../../stores/app-store';
import { ConnectionMode, Status } from '../../core/types';
import { invokeCalls, setupInvokeMock } from '../../__tests__/setup';
import { StreamerList } from './StreamerList';

const PC_STREAMER = {
  deviceId: 'pc-1',
  deviceName: 'My PC',
  addr: '192.168.1.10:9000',
  isOffline: false,
};

const INACTIVE_MIC_STATUS = {
  active: false,
  muted: false,
  inputLevel: 0,
  deviceId: null,
  deviceName: null,
  mode: null,
  ip: null,
};

const ACTIVE_MIC_STATUS = {
  active: true,
  muted: false,
  inputLevel: 0.5,
  deviceId: 'phone-1',
  deviceName: 'My PC',
  mode: ConnectionMode.Wifi,
  ip: '192.168.1.10',
};

beforeEach(() => {
  cleanup();
  setupInvokeMock({
    get_microphone_status: INACTIVE_MIC_STATUS,
    get_audio_sources: [[], { supportsProcessCapture: false, supportsVolumeSync: false }],
    get_process_list: [],
    establish_websocket: undefined,
    get_network_link_pair: null,
  });
  useAppStore.getState().init({
    deviceId: 'phone-1',
    deviceName: 'Test Phone',
    ip: '127.0.0.1',
  });
  useAppStore.getState().setStatus(Status.Listening);
});

describe('StreamerList', () => {
  it('shows empty state when scanning with no streamers', () => {
    useAppStore.getState().setStatus(Status.Listening);
    render(<StreamerList />);
    expect(screen.getByText(/正在扫描局域网中的电脑/i)).toBeTruthy();
  });

  it('renders streamer cards', () => {
    useAppStore.getState().setStatus(Status.Listening);
    useAppStore.getState().setDiscoveredStreamers([
      { deviceId: 'pc-1', deviceName: 'Desktop PC', addr: '192.168.1.10:9000', isOffline: false },
      { deviceId: 'pc-2', deviceName: 'Laptop', addr: '192.168.1.11:9000', isOffline: false },
    ]);
    render(<StreamerList />);
    expect(screen.getByText('Desktop PC')).toBeTruthy();
    expect(screen.getByText('Laptop')).toBeTruthy();
  });

  it('shows connect button for each streamer', () => {
    useAppStore.getState().setStatus(Status.Listening);
    useAppStore
      .getState()
      .setDiscoveredStreamers([
        { deviceId: 'pc-1', deviceName: 'My PC', addr: '192.168.1.10:9000', isOffline: false },
      ]);
    render(<StreamerList />);
    expect(screen.getByText('连接')).toBeTruthy();
  });

  it('shows disconnect for connected streamer', () => {
    const streamer = {
      deviceId: 'pc-1',
      deviceName: 'My PC',
      addr: '192.168.1.10:9000',
      isOffline: false,
    };
    useAppStore.getState().patch({
      status: Status.Connected,
      connectedStreamer: streamer,
      discoveredStreamers: [streamer],
    });
    render(<StreamerList />);
    expect(screen.getByText('断开')).toBeTruthy();
  });

  it('shows ADB label for localhost streamers', () => {
    useAppStore.getState().setStatus(Status.Listening);
    useAppStore
      .getState()
      .setDiscoveredStreamers([
        { deviceId: 'adb-1', deviceName: 'ADB PC', addr: '127.0.0.1:9000', isOffline: false },
      ]);
    render(<StreamerList />);
    expect(screen.getByText('ADB (USB 调试)')).toBeTruthy();
  });

  it('shows Pause button when status is Playing', () => {
    const streamer = {
      deviceId: 'pc-1',
      deviceName: 'My PC',
      addr: '192.168.1.10:9000',
      isOffline: false,
    };
    useAppStore.getState().patch({
      status: Status.Playing,
      connectedStreamer: streamer,
      discoveredStreamers: [streamer],
    });
    render(<StreamerList />);
    expect(screen.getByRole('button', { name: /暂停/i })).toBeTruthy();
  });

  it('shows Resume button when status is Paused', () => {
    const streamer = {
      deviceId: 'pc-1',
      deviceName: 'My PC',
      addr: '192.168.1.10:9000',
      isOffline: false,
    };
    useAppStore.getState().patch({
      status: Status.Paused,
      connectedStreamer: streamer,
      discoveredStreamers: [streamer],
    });
    render(<StreamerList />);
    expect(screen.getByRole('button', { name: /继续/i })).toBeTruthy();
  });

  it('scrolls without a visible scrollbar', () => {
    useAppStore.getState().setStatus(Status.Listening);
    render(<StreamerList />);
    const scroller = screen.getByLabelText('已发现的电脑设备').closest('.overflow-y-auto');
    expect(scroller).toBeTruthy();
    expect(scroller?.className).toContain('hide-scrollbar');
    expect(scroller?.className).not.toContain('custom-scrollbar');
  });

  it('renders both playback and microphone direction entries for each streamer', () => {
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);
    expect(screen.getByText('播放电脑声音')).toBeTruthy();
    expect(screen.getByText('手机作为麦克风')).toBeTruthy();
  });

  it('starts microphone capture with phone identity and shows level', async () => {
    setupInvokeMock({
      get_microphone_status: () => ACTIVE_MIC_STATUS,
      start_microphone_to_pc: undefined,
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));

    await waitFor(() => {
      const startCall = invokeCalls.find((c) => c.cmd === 'start_microphone_to_pc');
      expect(startCall).toBeTruthy();
      expect(startCall?.args).toEqual({
        ip: '192.168.1.10',
        deviceId: 'phone-1',
        deviceName: 'Test Phone',
        mode: ConnectionMode.Wifi,
      });
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
      expect(screen.getByLabelText('麦克风输入电平')).toBeTruthy();
      expect(screen.getByText('50%')).toBeTruthy();
      expect(screen.getByText('静音')).toBeTruthy();
      expect(screen.getByText('停止麦克风')).toBeTruthy();
    });
    expect(invokeCalls.some((c) => c.cmd === 'connect_to_streamer')).toBe(false);
    expect(useAppStore.getState().connectedStreamer).toBeNull();
  });

  it('keeps microphone inactive and shows an alert when permission is denied', async () => {
    setupInvokeMock({
      get_microphone_status: INACTIVE_MIC_STATUS,
      start_microphone_to_pc: () => {
        throw new Error('麦克风权限被拒绝，请在系统设置中允许录音后重试');
      },
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('麦克风权限被拒绝');
    expect(screen.queryByRole('region', { name: '手机麦克风状态' })).toBeNull();
    expect(screen.queryByText('静音')).toBeNull();
    expect(screen.queryByText('停止麦克风')).toBeNull();
    expect(useAppStore.getState().connectedStreamer).toBeNull();
  });

  it('mutes and stops the active microphone', async () => {
    let muted = false;
    setupInvokeMock({
      get_microphone_status: () => ({ ...ACTIVE_MIC_STATUS, muted }),
      start_microphone_to_pc: undefined,
      set_microphone_muted: () => {
        muted = true;
      },
      stop_microphone_to_pc: undefined,
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));
    await waitFor(() => {
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
    });

    fireEvent.click(screen.getByText('静音'));
    await waitFor(() => {
      expect(
        invokeCalls.some(
          (c) =>
            c.cmd === 'set_microphone_muted' &&
            typeof c.args === 'object' &&
            c.args !== null &&
            'muted' in c.args &&
            c.args.muted === true,
        ),
      ).toBe(true);
      expect(screen.getByText('取消静音')).toBeTruthy();
    });

    fireEvent.click(screen.getByText('停止麦克风'));
    await waitFor(() => {
      expect(invokeCalls.some((c) => c.cmd === 'stop_microphone_to_pc')).toBe(true);
      expect(screen.queryByRole('region', { name: '手机麦克风状态' })).toBeNull();
    });
  });

  it('auto-starts the microphone after connecting when default microphone is enabled', async () => {
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('播放电脑声音'));

    await waitFor(() => {
      expect(invokeCalls.some((c) => c.cmd === 'connect_to_streamer')).toBe(true);
    });
    await waitFor(() => {
      const micCall = invokeCalls.find((c) => c.cmd === 'start_microphone_to_pc');
      expect(micCall).toBeTruthy();
      expect((micCall?.args as Record<string, unknown>).autoPausePlayback).toBe(false);
    });
  });

  it('skips the microphone after connecting when default microphone is disabled', async () => {
    useAppStore.getState().updateSettings({ autoStartMicrophone: false });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('播放电脑声音'));

    await waitFor(() => {
      expect(invokeCalls.some((c) => c.cmd === 'connect_to_streamer')).toBe(true);
    });
    const { promise: settle, resolve: finishSettle } = Promise.withResolvers<void>();
    setTimeout(finishSettle, 50);
    await settle;
    expect(invokeCalls.some((c) => c.cmd === 'start_microphone_to_pc')).toBe(false);
  });

  it('keeps the active microphone running when starting playback', async () => {
    setupInvokeMock({
      get_microphone_status: () => ACTIVE_MIC_STATUS,
      connect_to_streamer: undefined,
      get_audio_sources: [[], { supportsProcessCapture: false, supportsVolumeSync: false }],
      get_process_list: [],
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    await waitFor(() => {
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
    });
    fireEvent.click(screen.getByText('播放电脑声音'));

    await waitFor(() => {
      expect(invokeCalls.some((c) => c.cmd === 'connect_to_streamer')).toBe(true);
    });
    expect(invokeCalls.some((c) => c.cmd === 'stop_microphone_to_pc')).toBe(false);
    expect(invokeCalls.some((c) => c.cmd === 'disconnect_from_streamer')).toBe(false);
    expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
  });

  it('keeps muted state when status polling returns stale data', async () => {
    let muted = false;
    setupInvokeMock({
      get_microphone_status: () => ({ ...ACTIVE_MIC_STATUS, muted }),
      start_microphone_to_pc: undefined,
      set_microphone_muted: () => {
        muted = true;
      },
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));
    await waitFor(() => {
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
    });

    fireEvent.click(screen.getByText('静音'));
    await waitFor(() => {
      expect(screen.getByText('取消静音')).toBeTruthy();
    });
    await new Promise((r) => setTimeout(r, 700));
    expect(screen.getByText('取消静音')).toBeTruthy();
  });

  it('keeps direction buttons enabled while stopping the microphone', async () => {
    const { promise: stopPromise, resolve: resolveStop } = Promise.withResolvers<void>();
    setupInvokeMock({
      get_microphone_status: () => ACTIVE_MIC_STATUS,
      start_microphone_to_pc: undefined,
      stop_microphone_to_pc: () => stopPromise,
    });
    useAppStore.getState().setDiscoveredStreamers([PC_STREAMER]);
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));
    await waitFor(() => {
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
    });

    fireEvent.click(screen.getByText('停止麦克风'));
    expect(screen.queryByRole('region', { name: '手机麦克风状态' })).toBeNull();
    expect(screen.getByText('手机作为麦克风').closest('button')?.disabled).toBe(false);
    expect(screen.getByText('播放电脑声音').closest('button')?.disabled).toBe(false);

    resolveStop?.();
    await waitFor(() => {
      expect(invokeCalls.some((c) => c.cmd === 'stop_microphone_to_pc')).toBe(true);
    });
  });

  it('starts the microphone without disconnecting an active playback connection', async () => {
    useAppStore.getState().patch({
      connectedStreamer: PC_STREAMER,
      status: Status.Playing,
      discoveredStreamers: [PC_STREAMER],
    });
    setupInvokeMock({
      get_microphone_status: () => ACTIVE_MIC_STATUS,
      start_microphone_to_pc: undefined,
    });
    render(<StreamerList />);

    fireEvent.click(screen.getByText('手机作为麦克风'));

    await waitFor(() => {
      expect(screen.getByRole('region', { name: '手机麦克风状态' })).toBeTruthy();
    });
    expect(
      invokeCalls.some(
        (c) =>
          c.cmd === 'disconnect_from_streamer' ||
          c.cmd === 'kill_playback' ||
          c.cmd === 'stop_microphone_to_pc',
      ),
    ).toBe(false);
    expect(screen.getByRole('button', { name: /暂停/i })).toBeTruthy();
    expect(screen.getByText('断开')).toBeTruthy();
  });
});
