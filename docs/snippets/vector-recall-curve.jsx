export const VectorRecallCurve = () => {
  const host = useRef(null);
  useEffect(() => {
    var figure = host.current;
    if (!figure) return undefined;
    /* everything the effect attaches is released through `stops` when the page unmounts the figure */
    var stops = [],
      gate = new AbortController();
    stops.push(function () {
      gate.abort();
    });
    function pick(name) {
      return figure.querySelector('[data-part="' + name + '"]');
    }
    function on(target, type, handler) {
      target.addEventListener(type, handler, { signal: gate.signal });
    }
    function watch(observer, target, options) {
      observer.observe(target, options);
      stops.push(function () {
        observer.disconnect();
      });
    }

    /* Top 10 with no filter on Cohere 1M (1024 dimensions), 100 queries against exact results: one row per budget the
   benchmark tried, as [budget, recall, p50 ms, p95 ms]. From the scheduled Cohere benchmark, run 47298682129 at commit 645462bf6. */
    var MEASURED = [
      [13, 0.823, 1.57, 1.74],
      [22, 0.883, 1.81, 2.05],
      [25, 0.899, 1.87, 2.15],
      [26, 0.901, 1.92, 2.2],
      [28, 0.906, 1.97, 2.26],
      [36, 0.925, 2.16, 2.53],
      [46, 0.94, 2.43, 2.81],
      [49, 0.941, 2.51, 2.93],
      [51, 0.946, 2.54, 2.96],
      [52, 0.949, 2.59, 3.01],
      [53, 0.951, 2.63, 3.04],
      [60, 0.96, 2.79, 3.23],
      [100, 0.983, 3.92, 4.48],
      [168, 0.989, 5.61, 6.4],
      [170, 0.99, 5.65, 6.41],
      [173, 0.99, 5.71, 6.51],
      [179, 0.99, 5.86, 6.68],
      [191, 0.991, 6.15, 6.99],
      [218, 0.994, 6.82, 7.71],
      [283, 0.995, 8.34, 9.41],
      [800, 0.998, 15.51, 22.45],
    ];
    /* Budgets named on the curve: the smallest measured budget that reached each recall target, and the default. */
    var CALLOUTS = [
      { budget: 26, text: "90% at 26" },
      { budget: 53, text: "95% at 53" },
      { budget: 100, text: "default 100: 98.3%", isDefault: true },
      { budget: 170, text: "99% at 170" },
    ];
    /* The budget axis in each scale, and the recall axis. Chosen to frame the measured points. */
    var SCALES = {
      linear: { from: 0, to: 300, ticks: [0, 50, 100, 150, 200, 250, 300] },
      log: { from: 10, to: 1000, ticks: [10, 20, 50, 100, 200, 500, 1000] },
    };
    var RECALL_FROM = 0.8,
      RECALL_TICKS = [0.8, 0.85, 0.9, 0.95, 1];

    var chart = pick("measured-chart"),
      chips = pick("measured-scale").children;
    var source = pick("measured-source"),
      scale = "linear";
    var SVG = "http://www.w3.org/2000/svg";
    function make(name, attrs, text) {
      var node = document.createElementNS(SVG, name);
      Object.keys(attrs).forEach(function (key) {
        node.setAttribute(key, attrs[key]);
      });
      if (text !== undefined) node.textContent = text;
      return node;
    }

    function render() {
      var width = chart.clientWidth - 24;
      if (width <= 0) return;
      var axis = SCALES[scale],
        points = MEASURED.filter(function (point) {
          return point[0] >= axis.from && point[0] <= axis.to;
        });
      var left = 46,
        right = 16,
        top = 30,
        recallHeight = 200,
        gap = 44,
        latencyHeight = 110,
        bottom = 42;
      var inner = width - left - right,
        latencyTop = top + recallHeight + gap,
        height = latencyTop + latencyHeight + bottom;
      var slowest = Math.max.apply(
          null,
          points.map(function (point) {
            return point[2];
          }),
        ),
        step = slowest > 10 ? 10 : 5,
        latencyTo = Math.ceil(slowest / step) * step;
      function X(budget) {
        var share =
          scale === "log"
            ? (Math.log(budget) - Math.log(axis.from)) /
              (Math.log(axis.to) - Math.log(axis.from))
            : (budget - axis.from) / (axis.to - axis.from);
        return left + share * inner;
      }
      function recallY(value) {
        return (
          top + (1 - (value - RECALL_FROM) / (1 - RECALL_FROM)) * recallHeight
        );
      }
      function latencyY(value) {
        return latencyTop + (1 - value / latencyTo) * latencyHeight;
      }

      var svg = make("svg", {
        viewBox: "0 0 " + width + " " + height,
        height: height,
        role: "img",
        "aria-label":
          "Recall at 10 and p50 latency against the probe budget. Recall rises from 82% at a budget of 13 to 95% at 53 and 99% at 170, then flattens. Latency rises steadily.",
      });
      /* grid and axes */
      RECALL_TICKS.forEach(function (tick) {
        svg.appendChild(
          make("line", {
            class: "vf-grid",
            x1: left,
            x2: left + inner,
            y1: recallY(tick),
            y2: recallY(tick),
          }),
        );
        svg.appendChild(
          make(
            "text",
            {
              class: "vf-tick",
              x: left - 8,
              y: recallY(tick) + 4,
              "text-anchor": "end",
            },
            Math.round(tick * 100) + "%",
          ),
        );
      });
      for (var tick = 0; tick <= latencyTo; tick += step) {
        svg.appendChild(
          make("line", {
            class: "vf-grid",
            x1: left,
            x2: left + inner,
            y1: latencyY(tick),
            y2: latencyY(tick),
          }),
        );
        svg.appendChild(
          make(
            "text",
            {
              class: "vf-tick",
              x: left - 8,
              y: latencyY(tick) + 4,
              "text-anchor": "end",
            },
            tick,
          ),
        );
      }
      axis.ticks.forEach(function (budget) {
        svg.appendChild(
          make(
            "text",
            {
              class: "vf-tick",
              x: X(budget),
              y: latencyTop + latencyHeight + 18,
              "text-anchor": "middle",
            },
            budget,
          ),
        );
      });
      svg.appendChild(
        make(
          "text",
          { class: "vf-title", x: left, y: top - 14 },
          "Recall, top 10",
        ),
      );
      svg.appendChild(
        make(
          "text",
          { class: "vf-title", x: left, y: latencyTop - 14 },
          "p50 latency, ms",
        ),
      );
      svg.appendChild(
        make(
          "text",
          {
            class: "vf-tick",
            x: left + inner,
            y: latencyTop + latencyHeight + 36,
            "text-anchor": "end",
          },
          "probe budget (paradedb.vector_cluster_max_probe)",
        ),
      );
      /* the two curves, a dot per measured budget */
      [
        [recallY, 1],
        [latencyY, 2],
      ].forEach(function (series) {
        svg.appendChild(
          make("path", {
            class: "vf-line",
            d: points
              .map(function (point, index) {
                return (
                  (index ? "L" : "M") +
                  X(point[0]).toFixed(1) +
                  " " +
                  series[0](point[series[1]]).toFixed(1)
                );
              })
              .join(""),
          }),
        );
        points.forEach(function (point) {
          svg.appendChild(
            make("circle", {
              class: "vf-dot",
              cx: X(point[0]),
              cy: series[0](point[series[1]]),
              r: 2.5,
            }),
          );
        });
      });
      /* named budgets on the recall curve */
      CALLOUTS.forEach(function (callout) {
        var point = points.filter(function (entry) {
          return entry[0] === callout.budget;
        })[0];
        if (!point) return;
        var x = X(point[0]),
          y = recallY(point[1]);
        svg.appendChild(
          make("circle", {
            class: "vf-mark" + (callout.isDefault ? " vf-default" : ""),
            cx: x,
            cy: y,
            r: 5,
          }),
        );
        if (callout.isDefault)
          svg.appendChild(
            make(
              "text",
              {
                class: "vf-callout",
                x: x - 4,
                y: y - 12,
                "text-anchor": "end",
              },
              callout.text,
            ),
          );
        else
          svg.appendChild(
            make(
              "text",
              { class: "vf-callout", x: x + 10, y: y + 17 },
              callout.text,
            ),
          );
      });
      /* the reading under the pointer: a line through both panels, the two points, and a tooltip */
      var cross = make("line", {
        class: "vf-cross",
        y1: top,
        y2: latencyTop + latencyHeight,
        visibility: "hidden",
      });
      var focusRecall = make("circle", {
          class: "vf-focus",
          r: 5,
          visibility: "hidden",
        }),
        focusLatency = make("circle", {
          class: "vf-focus",
          r: 5,
          visibility: "hidden",
        });
      var area = make("rect", {
        class: "vf-hit-area",
        x: left,
        y: top,
        width: inner,
        height: latencyTop + latencyHeight - top,
      });
      [cross, focusRecall, focusLatency, area].forEach(function (node) {
        svg.appendChild(node);
      });
      var tip = document.createElement("div");
      tip.className = "vf-tip";
      tip.hidden = true;
      function show(event) {
        var bounds = svg.getBoundingClientRect(),
          at = ((event.clientX - bounds.left) * width) / bounds.width,
          near = points[0];
        points.forEach(function (point) {
          if (Math.abs(X(point[0]) - at) < Math.abs(X(near[0]) - at))
            near = point;
        });
        var x = X(near[0]);
        cross.setAttribute("x1", x);
        cross.setAttribute("x2", x);
        focusRecall.setAttribute("cx", x);
        focusRecall.setAttribute("cy", recallY(near[1]));
        focusLatency.setAttribute("cx", x);
        focusLatency.setAttribute("cy", latencyY(near[2]));
        [cross, focusRecall, focusLatency].forEach(function (node) {
          node.setAttribute("visibility", "visible");
        });
        tip.innerHTML =
          "<b>Probe budget " +
          near[0] +
          "</b>Recall <span>" +
          (near[1] * 100).toFixed(1) +
          "%</span><br>p50 <span>" +
          near[2].toFixed(2) +
          " ms</span><br>p95 <span>" +
          near[3].toFixed(2) +
          " ms</span>";
        tip.hidden = false;
        var room = x + 12 + 14 + tip.offsetWidth < chart.clientWidth;
        tip.style.transform =
          "translate(" +
          (room ? x + 12 + 14 : x + 12 - 14 - tip.offsetWidth) +
          "px," +
          (top + recallHeight - 30) +
          "px)";
      }
      function hide() {
        tip.hidden = true;
        [cross, focusRecall, focusLatency].forEach(function (node) {
          node.setAttribute("visibility", "hidden");
        });
      }
      on(area, "pointermove", show);
      on(area, "pointerdown", show);
      on(area, "pointerleave", hide);

      chart.textContent = "";
      chart.appendChild(svg);
      chart.appendChild(tip);
      Array.prototype.forEach.call(chips, function (chip) {
        chip.setAttribute("aria-pressed", String(chip.dataset.scale === scale));
      });
      var beyond = MEASURED.filter(function (point) {
        return point[0] > axis.to;
      })
        .map(function (point) {
          return (
            " A budget of " +
            point[0] +
            " (recall " +
            (point[1] * 100).toFixed(1) +
            "%, p50 " +
            point[2].toFixed(1) +
            " ms) is beyond this axis."
          );
        })
        .join("");
      source.textContent =
        "Cohere Wikipedia embeddings, 1M rows, 1024 dimensions. Top 10, no filter, 100 queries, recall against exact results. " +
        "Latency with Postgres on 8 CPUs and max_parallel_workers_per_gather = 4." +
        beyond;
    }

    pick("measured-table").innerHTML =
      "<tr><th>Probe budget</th><th>Recall, top 10</th><th>p50 ms</th><th>p95 ms</th></tr>" +
      MEASURED.map(function (point) {
        return (
          "<tr><td>" +
          point[0] +
          "</td><td>" +
          (point[1] * 100).toFixed(1) +
          "%</td><td>" +
          point[2].toFixed(2) +
          "</td><td>" +
          point[3].toFixed(2) +
          "</td></tr>"
        );
      }).join("");
    Array.prototype.forEach.call(chips, function (chip) {
      on(chip, "click", function () {
        scale = chip.dataset.scale;
        render();
      });
    });
    watch(new ResizeObserver(render), chart);
    render();

    return function () {
      stops.forEach(function (stop) {
        stop();
      });
    };
  }, []);
  return (
    <figure
      ref={host}
      className="vector-figure not-prose"
      aria-label="Recall and latency against the probe budget, measured"
    >
      <div className="vf-toolbar">
        <span className="vf-label">Budget axis</span>
        <div
          className="vf-chips"
          data-part="measured-scale"
          role="group"
          aria-label="Scale of the budget axis"
        >
          <button type="button" data-scale="linear">
            Linear
          </button>
          <button type="button" data-scale="log">
            Log
          </button>
        </div>
      </div>
      <div className="vf-chart" data-part="measured-chart" />
      <figcaption className="vf-caption" data-part="measured-source" />
      <details className="vf-data">
        <summary>Data</summary>
        <table data-part="measured-table" />
      </details>
    </figure>
  );
};
