import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { VideoPlayer } from '../src/components/VideoPlayer';

describe('VideoPlayer', () => {
  it('uses its own controls instead of the browser ones', () => {
    const { container } = render(<VideoPlayer src="clip.mp4" />);
    const video = container.querySelector('video');
    expect(video).not.toBeNull();
    expect(video?.hasAttribute('controls')).toBe(false);
    expect(screen.getByRole('button', { name: 'Play' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Mute' })).toBeTruthy();
    expect(screen.getByRole('slider', { name: 'Volume' })).toBeTruthy();
    expect(screen.getByText('0:00 / 0:00')).toBeTruthy();
  });

  it('fills the window when full screen is not available', () => {
    const { container } = render(<VideoPlayer src="clip.mp4" />);
    const stage = container.querySelector('.player-stage') as HTMLDivElement;
    Object.defineProperty(stage, 'requestFullscreen', { value: undefined });
    fireEvent.click(screen.getByRole('button', { name: 'Full screen' }));
    expect(stage.classList.contains('is-filled')).toBe(true);
    fireEvent.keyDown(window, { key: 'Escape' });
    expect(stage.classList.contains('is-filled')).toBe(false);
  });

  it('renders live captions overlay and lets users toggle captions visibility', () => {
    const { container } = render(
      <VideoPlayer
        src="clip.mp4"
        captionFont="impact"
        captions={[{ id: 1, start_ms: 0, end_ms: 5000, text: 'Clip that!' }]}
      />,
    );
    const overlay = container.querySelector('.player-caption-overlay') as HTMLDivElement;
    expect(overlay.textContent).toBe('Clip that!');
    expect(overlay.style.display).toBe('block');
    expect(overlay.style.fontFamily).toContain('Impact');

    const ccBtn = screen.getByRole('button', { name: 'Hide captions' });
    fireEvent.click(ccBtn);
    expect(overlay.style.display).toBe('none');
    expect(screen.getByRole('button', { name: 'Show captions' })).toBeTruthy();
  });

  it('hides redundant inline overlay controls in editor monitor mode until fullscreen', () => {
    const fsRef: { current: (() => void) | null } = { current: null };
    const { container } = render(
      <VideoPlayer src="clip.mp4" hideInlineControls fullscreenControlRef={fsRef} />,
    );
    const stage = container.querySelector('.player-stage') as HTMLDivElement;
    Object.defineProperty(stage, 'requestFullscreen', { value: undefined });
    expect(container.querySelector('.player-controls')).toBeNull();
    expect(fsRef.current).toBeTypeOf('function');
  });

  it('remembers user preview volume and mute state across mounts', () => {
    window.localStorage.clear();
    const { unmount } = render(<VideoPlayer src="clip.mp4" />);
    const slider = screen.getByRole('slider', { name: 'Volume' }) as HTMLInputElement;
    fireEvent.change(slider, { target: { value: '0.65' } });
    unmount();

    render(<VideoPlayer src="clip2.mp4" />);
    const nextSlider = screen.getByRole('slider', { name: 'Volume' }) as HTMLInputElement;
    expect(nextSlider.value).toBe('0.65');
    expect(screen.getByRole('button', { name: 'Mute' })).toBeTruthy();
    window.localStorage.clear();
  });

  it('shows poster underneath and fades in video on loadeddata to prevent open flash', () => {
    const { container } = render(<VideoPlayer src="clip.mp4" poster="thumb.jpg" />);
    const video = container.querySelector('video') as HTMLVideoElement;
    expect(container.querySelector('img.player-poster')).not.toBeNull();
    expect(video.style.opacity).toBe('0');

    fireEvent.loadedData(video);
    expect(container.querySelector('img.player-poster')).toBeNull();
    expect(video.style.opacity).toBe('1');
  });
});
