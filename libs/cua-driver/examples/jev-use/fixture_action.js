function actOnFixture(value) {
  if (!this.isConnected || this.ownerDocument !== document ||
      this.form?.action !== location.origin + '/submit') {
    throw new Error('stale fixture control');
  }
  if (typeof value === 'string' && this.matches('input[name=value]:enabled')) {
    this.value = value;
    this.dispatchEvent(new Event('input', { bubbles: true }));
  } else if (arguments.length === 0 && this.matches('button[type=submit]:enabled')) {
    this.click();
  } else {
    throw new Error('unexpected fixture control');
  }
}
