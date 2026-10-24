// Observe real responses before an action; detach every listener on every exit.
const observe = async (page, event, matches, action, timeout = 30_000) => {
  const responses = Array(matches.length);
  let resolve, reject, timer;
  const received = new Promise((yes, no) => { resolve = yes; reject = no; });
  // An action may throw after the response timeout but before this wait is awaited.
  received.catch(() => {});
  const listener = response => {
    try {
      matches.forEach((match, index) => {
        if (!responses[index] && match(response)) responses[index] = response;
      });
      if (responses.filter(Boolean).length === matches.length) resolve(responses);
    } catch (error) { reject(error); }
  };
  page.on(event, listener);
  timer = setTimeout(() => reject(new Error(`Timed out waiting for real action ${event} events`)), timeout);
  try {
    await action();
    return await received;
  } finally {
    clearTimeout(timer);
    page.off(event, listener);
  }
};

const withResponses = (page, matches, action, timeout) => observe(page, 'response', matches, action, timeout);
module.exports.withResponses = withResponses;
module.exports.withEvent = async (page, event, match, action, timeout) =>
  (await observe(page, event, [match], action, timeout))[0];
module.exports.withResponse = async (page, match, action, timeout) =>
  (await withResponses(page, [match], action, timeout))[0];
