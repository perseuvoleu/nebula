/* nebula-artifact-v1 bridge: <script src="bridge.js"></script>, then window.nebula.approve(...) */
(function () {
  var PROTOCOL = "nebula-artifact-v1";
  var pending = [];

  window.addEventListener("message", function (e) {
    var m = e.data;
    if (!m || m.type !== "nebula:ack") return;
    var i = m.requestId ? pending.findIndex(function (p) { return p.id === m.requestId; }) : 0;
    if (i < 0 || !pending[i]) return;
    var p = pending.splice(i, 1)[0];
    clearTimeout(p.timer);
    p.resolve(m);
  });

  function post(msg) {
    var id = Math.random().toString(36).slice(2) + Date.now().toString(36);
    msg.protocol = PROTOCOL;
    msg.requestId = id;
    return new Promise(function (resolve) {
      var timer = setTimeout(function () {
        pending = pending.filter(function (p) { return p.id !== id; });
        resolve({ type: "nebula:ack", ok: false, error: "timeout" });
      }, 10000);
      pending.push({ id: id, resolve: resolve, timer: timer });
      (window.parent || window).postMessage(msg, "*");
    });
  }

  function action(type, label, payload) {
    return post({ type: "nebula:action", action: type, label: label || type, payload: payload || {} });
  }

  window.nebula = {
    approve: function (payload, label) { return action("approve", label || "Approve", payload); },
    reject: function (payload, label) { return action("reject", label || "Reject", payload); },
    comment: function (text, payload) { return action("comment", "Comment", Object.assign({ text: text }, payload)); },
    decision: function (title, why, payload) { return action("decision", title, Object.assign({ title: title, why: why }, payload)); },
    ticket: function (title, body, payload) { return action("ticket", title, Object.assign({ title: title, body: body }, payload)); },
    select: function (value, label) { return action("select", label || String(value), { value: value }); },
    nav: function (nodeId) { (window.parent || window).postMessage({ type: "nebula:nav", protocol: PROTOCOL, nodeId: nodeId }, "*"); }
  };
})();
