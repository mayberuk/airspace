const scope = document.querySelector('.scope');
const pause = scope.querySelector('.pause');
const label = pause.querySelector('span');

pause.addEventListener('click', () => {
  const paused = scope.classList.toggle('is-paused');
  label.textContent = paused ? 'Resume' : 'Pause';
});

scope.classList.add('can-animate');
pause.hidden = false;
