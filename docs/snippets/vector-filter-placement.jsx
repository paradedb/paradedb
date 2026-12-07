export const VectorFilterPlacement = () => {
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

    var reduced = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    /* canvas colors come from the figure's CSS variables, read again when the site theme changes */
    var ink = {};
    function readInk() {
      var style = getComputedStyle(figure);
      ["fg", "muted", "accent", "hit", "stage"].forEach(function (name) {
        ink[name] = style.getPropertyValue("--vf-" + name).trim();
      });
    }
    readInk();
    /* one frame loop: it runs while the figure is on screen and its clock is moving, and `wake` restarts it */
    var scene = null,
      running = 0,
      last = 0;
    function frame(now) {
      running = 0;
      if (!scene) return;
      var step = last ? Math.min(0.05, (now - last) / 1000) : 0;
      last = now;
      if (scene.started && !reduced) scene.clock += step;
      scene.draw();
      if (scene.visible && scene.moving())
        running = requestAnimationFrame(frame);
      else last = 0;
    }
    function wake() {
      if (!running) running = requestAnimationFrame(frame);
    }
    stops.push(function () {
      cancelAnimationFrame(running);
      scene = null;
    });

    function mulberry(seed) {
      return function () {
        seed |= 0;
        seed = (seed + 0x6d2b79f5) | 0;
        var t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
        t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
      };
    }
    function clamp01(t) {
      return t < 0 ? 0 : t > 1 ? 1 : t;
    }
    function easeOut(t) {
      return 1 - Math.pow(1 - clamp01(t), 3);
    }
    /* Grows from 0 to 1, passing 1 on the way. */
    function overshoot(t) {
      t = clamp01(t) - 1;
      return 1 + 3.4 * t * t * t + 2.4 * t * t;
    }
    /* A size multiplier that starts `amount` above 1 and settles over `settle` seconds. */
    function pop(since, amount, settle) {
      return since > 0 ? 1 + amount * Math.exp(-since / settle) : 1;
    }
    /* Keeps the side of a convex polygon where nx*x + ny*y <= d. */
    function clip(polygon, nx, ny, d) {
      var out = [];
      for (var i = 0; i < polygon.length; i++) {
        var a = polygon[i],
          b = polygon[(i + 1) % polygon.length],
          da = nx * a[0] + ny * a[1] - d,
          db = nx * b[0] + ny * b[1] - d;
        if (da <= 0) out.push(a);
        if (da <= 0 !== db <= 0) {
          var t = da / (da - db);
          out.push([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
        }
      }
      return out;
    }
    function nearestOf(centers, u, v) {
      var home = 0,
        best = Infinity;
      for (var j = 0; j < centers.length; j++) {
        var d =
          (u - centers[j][0]) * (u - centers[j][0]) +
          (v - centers[j][1]) * (v - centers[j][1]);
        if (d < best) {
          best = d;
          home = j;
        }
      }
      return home;
    }

    /* A toy table in a unit square: rows drawn around cluster centres, each row assigned to its nearest centre, and each
   cluster's cell (the part of the square nearer its centre than any other). Centres keep `gap` apart so cells are of
   similar size, and move to the middle of their rows before the cells are cut. */
    var CENTRE_PASSES = 3;
    function table(seed, rowCount, clusterCount, spread, gap) {
      var random = mulberry(seed),
        centers = [],
        rows = [],
        tries = 0,
        i,
        j;
      while (centers.length < clusterCount) {
        var candidate = [0.1 + random() * 0.8, 0.1 + random() * 0.8],
          clear = true;
        for (j = 0; j < centers.length; j++)
          if (
            Math.hypot(
              candidate[0] - centers[j][0],
              candidate[1] - centers[j][1],
            ) < gap
          )
            clear = false;
        if (clear || ++tries > 300) {
          centers.push(candidate);
          tries = 0;
        }
      }
      for (i = 0; i < rowCount; i++) {
        var origin = centers[Math.floor(random() * clusterCount)],
          angle = random() * 6.283,
          far = Math.sqrt(-2 * Math.log(random() + 1e-9)) * spread;
        rows.push({
          u: Math.min(
            0.975,
            Math.max(0.025, origin[0] + Math.cos(angle) * far),
          ),
          v: Math.min(
            0.975,
            Math.max(0.025, origin[1] + Math.sin(angle) * far),
          ),
          share: random(),
          cluster: 0,
          d: 0,
        });
      }
      for (var pass = 0; pass <= CENTRE_PASSES; pass++) {
        rows.forEach(function (row) {
          row.cluster = nearestOf(centers, row.u, row.v);
        });
        if (pass === CENTRE_PASSES) break;
        centers = centers.map(function (center, index) {
          var sumU = 0,
            sumV = 0,
            members = 0;
          rows.forEach(function (row) {
            if (row.cluster === index) {
              sumU += row.u;
              sumV += row.v;
              members++;
            }
          });
          return members ? [sumU / members, sumV / members] : center;
        });
      }
      var cells = centers.map(function (center, index) {
        var cell = [
          [0, 0],
          [1, 0],
          [1, 1],
          [0, 1],
        ];
        centers.forEach(function (other, otherIndex) {
          if (otherIndex === index) return;
          var nx = other[0] - center[0],
            ny = other[1] - center[1],
            length = Math.hypot(nx, ny);
          nx /= length;
          ny /= length;
          cell = clip(
            cell,
            nx,
            ny,
            (nx * (center[0] + other[0])) / 2 +
              (ny * (center[1] + other[1])) / 2,
          );
        });
        return cell;
      });
      return { rows: rows, centers: centers, cells: cells };
    }

    /* A canvas that keeps its backing store at the device's pixel ratio and reports its size and the square field in it. */
    function surface(canvas) {
      var self = { g: canvas.getContext("2d"), W: 0, H: 0, box: null, unit: 3 };
      function fit() {
        var bounds = canvas.getBoundingClientRect(),
          ratio = Math.min(2, window.devicePixelRatio || 1);
        if (!bounds.width || !bounds.height) return;
        self.W = bounds.width;
        self.H = bounds.height;
        canvas.width = Math.round(self.W * ratio);
        canvas.height = Math.round(self.H * ratio);
        self.g.setTransform(ratio, 0, 0, ratio, 0, 0);
        var pad = Math.max(12, Math.min(self.W, self.H) * 0.04),
          side = Math.min(self.W, self.H) - 2 * pad;
        self.box = { x: (self.W - side) / 2, y: (self.H - side) / 2, s: side };
        self.unit = Math.max(2.2, Math.min(4.6, side / 118));
        wake();
      }
      watch(new ResizeObserver(fit), canvas);
      fit();
      return self;
    }
    function square(g, x, y, side) {
      g.fillRect(x - side / 2, y - side / 2, side, side);
    }
    function ring(g, x, y, side) {
      g.strokeRect(x - side / 2, y - side / 2, side, side);
    }
    /* The query's position in the unit square for a pointer event, kept QUERY_MARGIN from the field's edge. */
    var QUERY_MARGIN = 0.06;
    function pointerAt(view, canvas, event) {
      var bounds = canvas.getBoundingClientRect();
      var u = (event.clientX - bounds.left - view.box.x) / view.box.s,
        v = (event.clientY - bounds.top - view.box.y) / view.box.s;
      return [
        Math.min(1 - QUERY_MARGIN, Math.max(QUERY_MARGIN, u)),
        Math.min(1 - QUERY_MARGIN, Math.max(QUERY_MARGIN, v)),
      ];
    }
    /* Calls `move` with the pointer's position while it is pressed on the canvas, and `release` when it lifts. */
    function draggable(view, canvas, move, release) {
      var held = false;
      on(canvas, "pointerdown", function (event) {
        held = true;
        canvas.setPointerCapture(event.pointerId);
        move(pointerAt(view, canvas, event));
      });
      on(canvas, "pointermove", function (event) {
        if (held) move(pointerAt(view, canvas, event));
      });
      ["pointerup", "pointercancel"].forEach(function (name) {
        on(canvas, name, function () {
          if (held) {
            held = false;
            release();
          }
        });
      });
    }
    function drawQuery(g, x, y, unit, since) {
      var landed = unit * 3.8 * overshoot(since / 0.35),
        thrown = since / 0.7;
      g.globalAlpha = 1;
      g.fillStyle = ink.stage;
      square(g, x, y, landed + 2);
      g.strokeStyle = ink.fg;
      g.lineWidth = 2;
      ring(g, x, y, landed);
      g.fillStyle = ink.fg;
      square(g, x, y, unit * 1.5);
      if (thrown < 1) {
        g.globalAlpha = 1 - thrown;
        g.lineWidth = 1;
        ring(g, x, y, unit * (4 + 22 * easeOut(thrown)));
      }
    }
    function drawHit(g, qx, qy, x, y, unit, since) {
      var grown = easeOut(since / 0.2),
        side = unit * 2.6 * overshoot(since / 0.3);
      g.globalAlpha = 1;
      g.strokeStyle = ink.hit;
      g.lineWidth = 1.5;
      g.beginPath();
      g.moveTo(qx, qy);
      g.lineTo(qx + (x - qx) * grown, qy + (y - qy) * grown);
      g.stroke();
      g.fillStyle = ink.stage;
      square(g, x, y, side + 3);
      g.fillStyle = ink.hit;
      square(g, x, y, side);
    }

    /* Rows a query returns. */
    var RESULTS = 10;

    var FILTER_ROWS = 800,
      FILTER_CLUSTERS = 12,
      FILTER_SPREAD = 0.085,
      FILTER_GAP = 0.18;
    /* The share of rows the filter keeps when the figure opens. */
    var FILTER_OPENS = 0.05;
    /* The side of a dropped row's mark, in units of the row size. */
    var DROP_SIDE = 2.2;
    /* The ring starts at RING_AT and takes RING_SPAN to pass the ten nearest rows; the search that filters as it goes keeps
   the same speed until it has ten matching rows, for at most RING_MOST. The finished list is filtered DROP_GAP later.
   OVER_GAP after that the inner LIMIT rises: the fetch circle grows at the ring's speed, for between OVER_LEAST and
   OVER_MOST, until ten of the fetched rows match. */
    var RING_AT = 0.35,
      RING_SPAN = 0.5,
      RING_MOST = 1.7,
      DROP_GAP = 0.3,
      OVER_GAP = 1,
      OVER_LEAST = 0.6,
      OVER_MOST = 2.4;
    /* The gap, in pixels, between the fetch circle and its label. */
    var LABEL_GAP = 14;

    var filter = (function () {
      var data = table(
          258,
          FILTER_ROWS,
          FILTER_CLUSTERS,
          FILTER_SPREAD,
          FILTER_GAP,
        ),
        random = mulberry(977);
      var sides = [
        {
          mode: "after",
          canvas: pick("filter-after"),
          hud: pick("filter-after-hud"),
          shown: "",
        },
        {
          mode: "during",
          canvas: pick("filter-during"),
          hud: pick("filter-during-hud"),
          shown: "",
        },
      ];
      var chips = pick("filter-share").children,
        fetchInput = pick("filter-fetch"),
        fetchOut = pick("filter-fetch-out"),
        duringBar = pick("filter-during-bar");
      var self = { clock: -1, visible: false, started: false };
      var share = FILTER_OPENS,
        q = [0.52, 0.5],
        order = [],
        matched = [],
        reachList = 1,
        reachMatched = 1,
        need = 0,
        most = 2 * RESULTS,
        manual = 0,
        fetchShown = "",
        spanMatched = RING_SPAN,
        dropAt = 0,
        overAt = 0,
        spanOver = 0,
        end = 0;

      function matches(row) {
        return row.share < share;
      }
      function solve() {
        data.rows.forEach(function (row) {
          row.d = Math.hypot(row.u - q[0], row.v - q[1]);
        });
        order = data.rows.slice().sort(function (a, b) {
          return a.d - b.d;
        });
        order.forEach(function (row, index) {
          row.rank = index;
        });
        matched = order.filter(matches).slice(0, RESULTS);
        reachList = order[RESULTS - 1].d;
        reachMatched = matched.length
          ? matched[matched.length - 1].d
          : reachList;
        /* the LIMIT an inner query needs for ten of its rows to match, or 0 when the table has fewer than ten */
        need = matched.length === RESULTS ? matched[RESULTS - 1].rank + 1 : 0;
        /* the LIMIT at the right end of the slider */
        most = need > RESULTS ? need : 2 * RESULTS;
        manual = 0;
        spanMatched = Math.min(
          RING_MOST,
          (RING_SPAN * reachMatched) / reachList,
        );
        dropAt = RING_AT + RING_SPAN + DROP_GAP;
        overAt = dropAt + OVER_GAP;
        spanOver =
          need > RESULTS
            ? Math.min(
                OVER_MOST,
                Math.max(
                  OVER_LEAST,
                  (RING_SPAN * (reachMatched - reachList)) / reachList,
                ),
              )
            : 0;
        end = Math.max(overAt + spanOver + 0.5, RING_AT + spanMatched + 0.5);
        fetchInput.max = most;
        fetchInput.disabled = need <= RESULTS;
        duringBar.style.width = (100 * RESULTS) / most + "%";
        Array.prototype.forEach.call(chips, function (chip) {
          chip.setAttribute(
            "aria-pressed",
            String(Number(chip.dataset.share) === share),
          );
        });
      }
      function replay(from) {
        self.started = true;
        manual = 0;
        self.clock = reduced ? end : from;
        wake();
      }
      function times(ratio) {
        return ratio < 10 ? ratio.toFixed(1) : String(Math.round(ratio));
      }
      /* How far the fetch circle has grown from the ten nearest rows to the tenth matching row, from 0 to 1. */
      function grownAt(time) {
        return spanOver ? clamp01((time - overAt) / spanOver) : 0;
      }

      Array.prototype.forEach.call(chips, function (chip) {
        on(chip, "click", function () {
          share = Number(chip.dataset.share);
          solve();
          replay(RING_AT - 0.05);
        });
      });
      on(pick("filter-replay"), "click", function () {
        replay(0);
      });
      on(pick("filter-new"), "click", function () {
        q = [0.2 + random() * 0.6, 0.2 + random() * 0.6];
        solve();
        replay(0);
      });
      /* dragging the slider sets the inner LIMIT by hand, and the figure shows the finished query for it */
      on(fetchInput, "input", function () {
        manual = Math.max(RESULTS, Math.min(most, Number(fetchInput.value)));
        fetchInput.value = manual;
        self.started = true;
        self.clock = end;
        wake();
      });
      sides.forEach(function (side) {
        side.view = surface(side.canvas);
        draggable(
          side.view,
          side.canvas,
          function (point) {
            q = point;
            solve();
            self.clock = end;
            wake();
          },
          function () {
            replay(RING_AT - 0.05);
          },
        );
      });
      pick("filter-during-out").textContent = "LIMIT " + RESULTS;
      solve();

      function drawSide(side) {
        var view = side.view;
        if (!view.box) return;
        var g = view.g,
          box = view.box,
          unit = view.unit,
          time = self.clock,
          during = side.mode === "during";
        function X(u) {
          return box.x + u * box.s;
        }
        function Y(v) {
          return box.y + v * box.s;
        }
        var qx = X(q[0]),
          qy = Y(q[1]),
          reach = during ? reachMatched : reachList,
          span = during ? spanMatched : RING_SPAN;
        var scan = (time - RING_AT) / span,
          radius = reach * clamp01(scan);
        /* the inner query's LIMIT and the circle that holds that many rows */
        var filtered = !during && time > dropAt,
          grown = grownAt(time),
          fetchRadius = reachList + (reachMatched - reachList) * grown,
          fetched = RESULTS;
        if (manual) {
          fetched = manual;
          fetchRadius = order[manual - 1].d;
        } else if (grown >= 1) fetched = need;
        else
          while (fetched < need && grown > 0 && order[fetched].d <= fetchRadius)
            fetched++;
        g.clearRect(0, 0, view.W, view.H);
        g.save();
        g.beginPath();
        g.rect(box.x, box.y, box.s, box.s);
        g.clip();
        if (scan > 0 && scan < 1) {
          g.globalAlpha = 0.8 * (1 - scan * scan * scan);
          g.strokeStyle = ink.fg;
          g.lineWidth = 1.5;
          g.beginPath();
          g.arc(qx, qy, radius * box.s, 0, 6.2832);
          g.stroke();
        }
        var shown = filtered ? clamp01((time - dropAt) / 0.2) : 0;
        if (filtered) {
          g.globalAlpha = 0.6 * shown;
          g.strokeStyle = ink.fg;
          g.lineWidth = 1.2;
          g.setLineDash([4, 4]);
          g.beginPath();
          g.arc(qx, qy, fetchRadius * box.s, 0, 6.2832);
          g.stroke();
          g.setLineDash([]);
        }
        var hits = [],
          dropped = [],
          candidates = 0;
        data.rows.forEach(function (row) {
          var match = matches(row),
            inside = scan > 0 && row.d <= radius,
            reachedAt = RING_AT + (row.d / reach) * span;
          var alpha = match ? 0.9 : 0.34,
            size = unit * (match ? 1.15 : 1);
          g.fillStyle = match ? ink.accent : ink.muted;
          if (during) {
            if (inside && matched.indexOf(row) >= 0) {
              hits.push({ row: row, since: time - reachedAt });
              return;
            }
            if (inside && !match) alpha = 0.16;
          } else if (filtered && row.rank < fetched) {
            /* a fetched row: returned when it matches, dropped when it does not */
            var passedAt =
              manual || row.rank < RESULTS
                ? dropAt
                : overAt +
                  (spanOver * (row.d - reachList)) / (reachMatched - reachList);
            if (match) hits.push({ row: row, since: time - passedAt });
            else dropped.push(row);
            return;
          } else if (inside && row.rank < RESULTS) {
            candidates++;
            g.globalAlpha = 1;
            g.fillStyle = ink.stage;
            square(
              g,
              X(row.u),
              Y(row.v),
              unit * 2.4 * pop(time - reachedAt, 0.8, 0.14) + 3,
            );
            g.fillStyle = ink.fg;
            alpha = 1;
            size = unit * 2.4 * pop(time - reachedAt, 0.8, 0.14);
          }
          g.globalAlpha = alpha;
          square(g, X(row.u), Y(row.v), size);
        });
        g.restore();
        /* a fetched row the filter removes: a struck-out outline where it was */
        dropped.forEach(function (row) {
          var x = X(row.u),
            y = Y(row.v),
            half = unit * DROP_SIDE * 0.5;
          g.globalAlpha = 1;
          g.fillStyle = ink.stage;
          square(g, x, y, unit * DROP_SIDE + 2);
          g.strokeStyle = ink.muted;
          g.lineWidth = 1.2;
          ring(g, x, y, unit * DROP_SIDE);
          g.beginPath();
          g.moveTo(x - half, y + half);
          g.lineTo(x + half, y - half);
          g.stroke();
        });
        hits.forEach(function (hit) {
          drawHit(g, qx, qy, X(hit.row.u), Y(hit.row.v), unit, hit.since);
        });
        /* the inner LIMIT, named on its circle: above it, or below when there is no room above */
        if (filtered) {
          var label = "LIMIT " + fetched,
            edge = fetchRadius * box.s;
          g.font = "500 11px ui-monospace, SFMono-Regular, Menlo, monospace";
          g.textAlign = "center";
          g.textBaseline = "middle";
          var wide = g.measureText(label).width + 10,
            lx = Math.min(
              box.x + box.s - wide / 2 - 4,
              Math.max(box.x + wide / 2 + 4, qx),
            ),
            ly = qy - edge - LABEL_GAP;
          if (ly < box.y + LABEL_GAP) ly = qy + edge + LABEL_GAP;
          if (ly > box.y + box.s - LABEL_GAP) ly = box.y + LABEL_GAP;
          g.globalAlpha = shown;
          g.fillStyle = ink.stage;
          g.fillRect(lx - wide / 2, ly - 9, wide, 18);
          g.fillStyle = ink.fg;
          g.fillText(label, lx, ly);
        }
        if (time >= 0) drawQuery(g, qx, qy, unit, time);
        g.globalAlpha = 1;

        /* the slider follows the inner LIMIT unless it is being dragged */
        if (!during) {
          var fetchText =
            "LIMIT " +
            fetched +
            (fetched > RESULTS ? " · " + times(fetched / RESULTS) + "×" : "");
          if (fetchText !== fetchShown) {
            fetchShown = fetchText;
            fetchOut.textContent = fetchText;
            if (!manual) fetchInput.value = fetched;
          }
        }

        /* the outcome under the field: one slot per row the query asked for, the count, and a line saying why */
        var slots = "",
          count = hits.length,
          word = "returned",
          note,
          i;
        if (!during && !filtered) {
          count = candidates;
          word = "fetched";
        }
        for (i = 0; i < RESULTS; i++)
          slots +=
            '<i class="' +
            (i >= count
              ? ""
              : word === "fetched"
                ? "vf-slot-held"
                : "vf-slot-hit") +
            '"></i>';
        if (during)
          note =
            "Rows that do not match are skipped during the search, so the LIMIT stays " +
            RESULTS +
            ".";
        else if (!filtered)
          note = "The inner query fetches the " + RESULTS + " nearest rows.";
        else {
          note =
            dropped.length === 0
              ? "All <b>" + fetched + "</b> rows fetched match the filter."
              : dropped.length === fetched
                ? "None of the <b>" +
                  fetched +
                  "</b> rows fetched match the filter."
                : "<b>" +
                  dropped.length +
                  "</b> of the <b>" +
                  fetched +
                  "</b> rows fetched do not match and are dropped.";
          if (count < RESULTS)
            note += " A larger LIMIT is needed to return " + RESULTS + ".";
          else if (fetched > RESULTS)
            note +=
              " The LIMIT that returns " +
              RESULTS +
              " changes with the query and the filter.";
        }
        var html =
          '<p class="vf-result-count"><b' +
          (word === "returned" && count === RESULTS ? ' class="vf-hit"' : "") +
          ">" +
          count +
          "</b> of " +
          RESULTS +
          " " +
          word +
          '</p><div class="vf-slots">' +
          slots +
          '</div><p class="vf-result-note">' +
          note +
          "</p>";
        if (html !== side.shown) {
          side.shown = html;
          side.hud.innerHTML = html;
        }
      }
      self.start = function () {
        replay(0);
      };
      self.moving = function () {
        return !reduced && self.clock < end + 0.2;
      };
      self.draw = function () {
        sides.forEach(drawSide);
      };
      return self;
    })();

    scene = filter;
    /* The figure plays the first time PLAY_VISIBLE of it is on screen. One taller than the window plays once it covers
       PLAY_SCREEN of the window. The observer reports at PLAY_CHECKS even steps on the way to PLAY_VISIBLE. */
    var PLAY_VISIBLE = 0.4,
      PLAY_SCREEN = 0.6,
      PLAY_CHECKS = 8;
    var playSteps = [];
    for (var check = 0; check <= PLAY_CHECKS; check++)
      playSteps.push((PLAY_VISIBLE * check) / PLAY_CHECKS);
    watch(
      new IntersectionObserver(
        function (entries) {
          var seen = entries[0];
          if (!scene) return;
          scene.visible = seen.isIntersecting;
          var enough =
            seen.intersectionRatio >= PLAY_VISIBLE ||
            seen.intersectionRect.height >= window.innerHeight * PLAY_SCREEN;
          if (enough && !scene.started) scene.start();
          wake();
        },
        { threshold: playSteps },
      ),
      figure,
    );
    watch(
      new MutationObserver(function () {
        readInk();
        wake();
      }),
      document.documentElement,
      { attributes: true, attributeFilter: ["class"] },
    );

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
      aria-label="A filter applied after the search compared with one applied during it"
    >
      <div className="vf-toolbar">
        <span className="vf-label">Filter keeps</span>
        <div
          className="vf-chips"
          data-part="filter-share"
          role="group"
          aria-label="Share of rows the filter keeps"
        >
          <button type="button" data-share="0.5">
            50%
          </button>
          <button type="button" data-share="0.2">
            20%
          </button>
          <button type="button" data-share="0.05">
            5%
          </button>
        </div>
        <span className="vf-spacer" />
        <button className="vf-btn" data-part="filter-replay" type="button">
          Replay
        </button>
        <button className="vf-btn" data-part="filter-new" type="button">
          New query
        </button>
      </div>
      <div className="vf-pair">
        <div className="vf-side">
          <p className="vf-side-title">
            Filter after the search (post-filtering)
            <span>WHERE in an outer query</span>
          </p>
          <div className="vf-stage">
            <canvas
              data-part="filter-after"
              role="img"
              aria-label="The inner query fetches the ten nearest rows. The ones that do not match the filter are then struck out, so fewer than ten are returned. The LIMIT of the inner query then rises, and a dashed circle grows around the fetched rows, until ten of them match. Every fetched row that does not match is struck out."
            />
          </div>
          <div className="vf-fetch">
            <div className="vf-ctl-head">
              <span>Inner query</span>
              <output data-part="filter-fetch-out" />
            </div>
            <input
              type="range"
              data-part="filter-fetch"
              aria-label="LIMIT of the inner query"
              min="0"
              max="20"
              step="1"
              defaultValue="10"
            />
          </div>
          <div className="vf-result" data-part="filter-after-hud" />
        </div>
        <div className="vf-side">
          <p className="vf-side-title">
            Filter during the search (pre-filtering)
            <span>WHERE beside ORDER BY ... LIMIT</span>
          </p>
          <div className="vf-stage">
            <canvas
              data-part="filter-during"
              role="img"
              aria-label="Rows that do not match the filter are skipped as the search spreads, until ten matching rows are found."
            />
          </div>
          <div className="vf-fetch">
            <div className="vf-ctl-head">
              <span>Query</span>
              <output data-part="filter-during-out" />
            </div>
            <div className="vf-meter">
              <i data-part="filter-during-bar" />
            </div>
          </div>
          <div className="vf-result" data-part="filter-during-hud" />
        </div>
      </div>
      <div className="vf-foot-legend">
        <ul className="vf-legend">
          <li>
            <i className="vf-q" />
            Query
          </li>
          <li>
            <i className="vf-match" />
            Matches the filter
          </li>
          <li>
            <i className="vf-other" />
            Does not match
          </li>
          <li>
            <i className="vf-hitmark" />
            Returned
          </li>
          <li>
            <i className="vf-dropped" />
            Fetched, then dropped by the filter
          </li>
        </ul>
      </div>
      <figcaption className="vf-caption">
        An illustration on a toy table in two dimensions. Counts are of the
        picture, not measurements.
      </figcaption>
    </figure>
  );
};
