(username, password) => {
  // Navigation can race with the browser protocol's URL check.
  if (location.origin !== "https://identity.vwgroup.io" || location.pathname !== "/u/login") {
    return false;
  }
  const form = document.querySelector('form[data-form-primary="true"]');
  const userField = form?.querySelector('input#username[name="username"][type="text"]');
  const passField = form?.querySelector('input#password[name="password"][type="password"]');
  const submit = form?.querySelector('button[type="submit"][data-action-button-primary="true"]');
  if (!userField || !passField || !submit ||
      [userField, passField, submit].some((field) =>
        field.form !== form || field.matches(":disabled") || !field.getClientRects().length) ||
      userField.readOnly || passField.readOnly ||
      submit.hasAttribute("formaction") || submit.hasAttribute("formmethod") ||
      form.method !== "post" || new URL(form.action).origin !== location.origin) {
    return false;
  }
  userField.value = username;
  passField.value = password;
  submit.click();
  return true;
}
