const ports = new Set();
let events;

function notifyPages() {
    for (const port of ports) port.postMessage("check");
}

self.onconnect = ({ ports: [port] }) => {
    ports.add(port);
    port.onmessage = ({ data }) => {
        if (data !== "disconnect") return;
        ports.delete(port);
        port.close();
        if (ports.size === 0) {
            events.close();
            events = undefined;
        }
    };
    if (!events) {
        events = new EventSource("/_preview/changes");
        events.onopen = notifyPages;
        events.onmessage = notifyPages;
    }
    port.postMessage("check");
};
