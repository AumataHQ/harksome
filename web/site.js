'use strict';
const examples = {
  later: ['Maya asked to revisit the project in May.', 'Pause follow-ups until May', 'Cancel the Friday reminder. Ask the agent to check her history again on May 1.'],
  detail: ['Maya asked for pricing.', 'Prepare a proposal for review', 'Stop the generic follow-up. Draft a reply using the current offer and ask the owner to check it.'],
  stop: ['Maya asked to be removed.', 'Stop outreach', 'Record the opt-out and cancel pending touches. Future plans must respect that preference.']
};
const choices = document.querySelectorAll('[data-choice]');
for (const button of choices) button.addEventListener('click', () => {
  for (const item of choices) item.setAttribute('aria-pressed', String(item === button));
  const lines = examples[button.dataset.choice];
  ['reply','proposal','explain'].forEach((id,i) => {document.getElementById(id).textContent=lines[i];});
});
const copy = document.getElementById('copy');
copy.addEventListener('click',async()=>{
  const code=document.querySelector('.copy code');
  try {
    await navigator.clipboard.writeText(code.textContent);
    copy.textContent='Copied';
  } catch {
    const range=document.createRange();
    range.selectNodeContents(code);
    const selection=window.getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    copy.textContent='Selected';
  }
});
