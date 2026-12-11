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
});
