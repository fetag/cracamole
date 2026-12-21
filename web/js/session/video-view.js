// The <video> element that renders one H.264 stream (Phase 3 Stage 0e,
// extended to VNC in D-15) and its fitted layout: created when the first
// track arrives, laid out fitted to the mount (letterboxed, centered, never
// enlarged past 1:1 — the same policy as the classic canvas display), and
// re-fitted whenever the mount changes size. guac.js maps pointer
// coordinates onto the remote desktop with the same fit (video-fit.js).
//
// VNC keeps the server's fixed framebuffer resolution, so a large desktop
// (e.g. 2560x1440) must fit inside the window instead of overflowing it;
// RDP resizes the desktop server-side and the fit is ~1:1 there.

import { fitVideo } from './video-fit.js';

/**
 * Create the video view for one mount.
 *
 * @param {HTMLElement} mount  element the <video> is appended to and observed
 * @param {() => void} onLayout  fired after every layout attempt; the caller
 *     gates "the stream renders" on it
 * @returns {{
 *   attach: (stream: MediaStream) => HTMLVideoElement,
 *   element: () => ?HTMLVideoElement,
 *   dispose: () => void,
 * }}
 */
export function createVideoView(mount, onLayout) {
  let video = null;
  let observer = null;

  // Inline geometry is the one place this layer writes styles: it is
  // per-stream runtime data, which no class or token can express (the vendor
  // display does the same for its own canvas). Physical width/height/left/top
  // are used because Guacamole.Mouse maps pointers through offsetLeft/
  // offsetTop, which reflect exactly these layout properties.
  const layout = () => {
    if (!video || !video.videoWidth || !video.videoHeight) return;
    const geometry = fitVideo(
      video.videoWidth,
      video.videoHeight,
      mount.clientWidth,
      mount.clientHeight,
    );
    if (geometry) {
      video.style.width = geometry.width + 'px';
      video.style.height = geometry.height + 'px';
      video.style.left = geometry.offsetX + 'px';
      video.style.top = geometry.offsetY + 'px';
    }
    onLayout();
  };

  const attach = stream => {
    if (!video) {
      video = document.createElement('video');
      video.className = 'terminal-video';
      video.setAttribute('aria-label', '遠端桌面畫面');
      video.autoplay = true;
      video.muted = true;
      video.playsInline = true;
      video.addEventListener('loadedmetadata', layout);
      video.addEventListener('resize', layout);
      mount.append(video);
      // Re-fit when the mount itself changes size (window resize): the stream
      // resolution is fixed, so the fitted rectangle must follow the mount.
      if (typeof ResizeObserver !== 'undefined') {
        observer = new ResizeObserver(layout);
        observer.observe(mount);
      }
    }
    video.srcObject = stream;
    return video;
  };

  const dispose = () => {
    if (observer) {
      observer.disconnect();
      observer = null;
    }
    if (video) {
      video.remove();
      video = null;
    }
  };

  return {
    attach,
    element: () => video,
    dispose,
  };
}