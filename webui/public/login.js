const languages = navigator.languages?.length ? navigator.languages : [navigator.language || ''];
const useChinese = languages.some((language) => /^zh(?:-|$)/i.test(language));
const text = useChinese
  ? {
      hint: '请输入在模块设置中配置的 WebUI 密码。',
      label: '密码',
      action: '登录',
      failed: '密码错误',
      rateLimited: '尝试次数过多，请稍后再试',
      unavailable: '服务不可用',
    }
  : {
      hint: 'Enter the WebUI password configured in the module settings.',
      label: 'Password',
      action: 'Sign in',
      failed: 'Incorrect password',
      rateLimited: 'Too many attempts. Try again later.',
      unavailable: 'Service unavailable',
    };

document.documentElement.lang = useChinese ? 'zh-CN' : 'en';
document.getElementById('login-hint').textContent = text.hint;
document.getElementById('login-label').textContent = text.label;
document.getElementById('login-submit').textContent = text.action;

const form = document.getElementById('login-form');
const input = document.getElementById('login-password');
const error = document.getElementById('login-error');
const button = document.getElementById('login-submit');

function showError(message) {
  error.textContent = message;
  error.hidden = false;
}

form.addEventListener('submit', async (event) => {
  event.preventDefault();
  if (button.disabled) return;
  const password = input.value;
  if (!password) return;
  button.disabled = true;
  error.hidden = true;
  try {
    const response = await fetch('/api/login', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password }),
      credentials: 'same-origin',
    });
    input.value = '';
    if (response.ok) {
      window.location.replace('/');
      return;
    }
    if (response.status === 429) showError(text.rateLimited);
    else if (response.status === 400 || response.status === 401) showError(text.failed);
    else showError(text.unavailable);
  } catch {
    showError(text.unavailable);
  } finally {
    button.disabled = false;
  }
});
