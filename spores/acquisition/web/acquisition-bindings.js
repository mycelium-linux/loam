/* Platform bindings for the Soil/Mu acquisition surface.
 * This file only reads dropped/pasted/selected input into the existing form
 * fields and asks for explicit confirmation. It owns no queue, no state and
 * never adds a job itself; Soil/Mu + canonical Loam own everything else. */
(() => {
  const form = document.getElementById('acquisition-add-form');
  if (!form) return;
  const magnet = document.getElementById('acquisition-magnet');
  const fileInput = document.getElementById('acquisition-torrent-file');
  const hiddenBase64 = document.getElementById('acquisition-torrent-base64');
  const summary = document.getElementById('acquisition-source-summary');
  const errorBox = document.getElementById('acquisition-form-error');
  const drop = document.getElementById('acquisition-drop-target');

  const setError = (text) => {
    if (!errorBox) return;
    errorBox.textContent = text || '';
    errorBox.hidden = !text;
  };
  const setSummary = (text) => {
    if (summary) summary.textContent = text;
  };
  const clearFile = () => {
    if (fileInput) fileInput.value = '';
    if (hiddenBase64) hiddenBase64.value = '';
  };
  const readTorrent = (file) => {
    if (!file) return;
    if (!/\.torrent$/i.test(file.name) && file.type !== 'application/x-bittorrent') {
      setError('Only .torrent files can be dropped; paste a magnet URI as text instead.');
      return;
    }
    if (file.size > 8 * 1024 * 1024) {
      setError('.torrent is larger than the 8 MiB bound.');
      return;
    }
    const reader = new FileReader();
    reader.onerror = () => setError('Could not read the dropped .torrent file.');
    reader.onload = () => {
      if (magnet) magnet.value = '';
      if (hiddenBase64) hiddenBase64.value = String(reader.result || '');
      setSummary(`Source: .torrent file "${file.name}" (${file.size} bytes), staged to the acquisition VFS on explicit add.`);
      setError('');
    };
    reader.readAsDataURL(file);
  };
  const sourceKind = () => {
    if (hiddenBase64 && hiddenBase64.value) return 'torrent-file';
    if (magnet && magnet.value.trim()) return 'magnet';
    return '';
  };

  if (magnet) {
    magnet.addEventListener('input', () => {
      if (magnet.value.trim()) {
        clearFile();
        setSummary('Source: magnet URI pasted/typed. Nothing is fetched until you confirm and submit.');
      } else {
        setSummary('No source selected. Paste a magnet URI, drop it as text, or choose a local .torrent.');
      }
      setError('');
    });
  }
  if (fileInput) {
    fileInput.addEventListener('change', () => readTorrent(fileInput.files && fileInput.files[0]));
  }
  if (drop) {
    drop.addEventListener('dragover', (event) => {
      event.preventDefault();
      drop.classList.add('is-dragging');
    });
    drop.addEventListener('dragleave', () => drop.classList.remove('is-dragging'));
    drop.addEventListener('drop', (event) => {
      event.preventDefault();
      drop.classList.remove('is-dragging');
      const files = event.dataTransfer && event.dataTransfer.files;
      if (files && files.length) {
        if (files.length !== 1) return setError('Drop one .torrent file at a time.');
        readTorrent(files[0]);
        return;
      }
      const text = event.dataTransfer ? event.dataTransfer.getData('text/uri-list') || event.dataTransfer.getData('text/plain') : '';
      const uri = String(text || '').split(/\r?\n/).map((line) => line.trim()).find((line) => line.startsWith('magnet:?'));
      if (!uri) return setError('Dropped text does not contain a magnet:? URI. Nothing was added.');
      clearFile();
      if (magnet) magnet.value = uri;
      setSummary('Source: dropped magnet URI. Review profile, durability and destination, then confirm explicitly.');
      setError('');
    });
  }
  form.addEventListener('submit', (event) => {
    const kind = sourceKind();
    const confirm = document.getElementById('acquisition-confirm');
    if (!kind) {
      event.preventDefault();
      setError('Choose a .torrent file or paste/drop a magnet URI first.');
      return;
    }
    if (kind === 'magnet' && !magnet.value.trim().startsWith('magnet:?')) {
      event.preventDefault();
      setError('Magnet source must start with magnet:?.');
      return;
    }
    if (!confirm || !confirm.checked) {
      event.preventDefault();
      setError('Check the explicit confirmation box after reviewing source, profile, durability and destination.');
      return;
    }
    const profile = form.querySelector('select[name="profile"]');
    if (profile && profile.value === 'vpn') {
      const vpn = form.querySelector('select[name="vpn_profile"]');
      if (!vpn || !vpn.value) {
        event.preventDefault();
        setError('VPN profile is unavailable or unselected; no direct fallback is allowed.');
        return;
      }
    }
    if (!window.confirm('Queue this explicit acquisition now?')) event.preventDefault();
  });
})();
