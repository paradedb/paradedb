export const VectorQuerySteps = () => {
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

    /* The picture: rows, clusters, a cluster's spread as a share of the field, the gap between cluster centres, rows
       returned, clusters the query reads, and the share of rows the filter keeps. Chosen by eye. */
    var ROWS = 420,
      CLUSTERS = 14,
      SPREAD = 0.075,
      GAP = 0.18,
      RESULTS = 10,
      BUDGET = 3,
      KEEPS = 0.25;
    /* The placed query finds between EDGE_LEAST and EDGE_MOST of its ten nearest rows, so the search step shows a miss.
       At most LIST_KEEPS of the rows it returns match the filter, and the clusters it reads hold ten that do. */
    var EDGE_LEAST = 7,
      EDGE_MOST = 9,
      LIST_KEEPS = 4,
      EDGE_TRIES = 600;
    /* Timelines, in seconds from the start of a step. Cluster: rows appear over ROWS_SPAN, then cells are drawn from
       CELL_AT, one every CELL_STAGGER, each fading in over CELL_FADE and staying tinted for CELL_FLASH after that.
       Search: the query lands at 0, clusters outline from ROUTE one every STAGGER, the ring spreads for SCAN_SPAN,
       results are picked one every PICK_STEP, and missed neighbors show after MISS_GAP. Filter: matching rows are
       marked over MARK_SPAN, then the ring and the picks run as in the search. A step holds for HOLD before the next
       one starts on its own. */
    var ROWS_SPAN = 0.6,
      CELL_AT = 0.75,
      CELL_STAGGER = 0.06,
      CELL_FADE = 0.35,
      CELL_FLASH = 0.5;
    var ROUTE = 0.3,
      STAGGER = 0.12,
      SCAN_GAP = 0.12,
      SCAN_SPAN = 0.6,
      PICK_GAP = 0.08,
      PICK_STEP = 0.05,
      MISS_GAP = 0.12;
    var MARK_SPAN = 0.4,
      HOLD = 1.8;
    var STEPS = [
      { name: "Cluster", text: "Nearby vectors are grouped into clusters." },
      {
        name: "Search",
        text: "A query ranks the clusters and reads the nearest ones. A neighbor in a cluster it did not read is missed.",
      },
      {
        name: "Filter",
        text: "Rows that do not match the filter are skipped as the clusters are read. The result is the nearest rows among those that match.",
      },
    ];

    var steps = (function () {
      var canvas = pick("steps-field"),
        view = surface(canvas),
        data = table(11, ROWS, CLUSTERS, SPREAD, GAP);
      var chips = pick("steps-chips").children;
      var elCount = pick("steps-count"),
        elName = pick("steps-name"),
        elText = pick("steps-text"),
        elStats = pick("steps-stats"),
        elNote = pick("steps-note");
      var random = mulberry(4021);
      var self = { clock: -1, visible: false, started: false };
      var step = 0,
        auto = true,
        q = [0.5, 0.5];
      var rank = [],
        cellAt = [],
        truth = [],
        read = [],
        results = [],
        missed = [],
        picks = [],
        keptOfList = 0,
        reach = 1;
      var scanAt = 0,
        pickAt = 0,
        missAt = 0,
        ends = [0, 0, 0],
        shown = "";

      function matches(row) {
        return row.share < KEEPS;
      }
      function nearer(a, b) {
        return a.d - b.d;
      }
      /* Works out all three steps for the query: the order it reads clusters in, the rows in the ones it reads, the
         ten nearest of those with and without the filter, and the true ten nearest it did not reach. */
      function solve() {
        data.centers
          .map(function (center, index) {
            return {
              index: index,
              d: Math.hypot(center[0] - q[0], center[1] - q[1]),
            };
          })
          .sort(nearer)
          .forEach(function (entry, position) {
            rank[entry.index] = position;
          });
        data.rows.forEach(function (row) {
          row.d = Math.hypot(row.u - q[0], row.v - q[1]);
        });
        truth = data.rows.slice().sort(nearer).slice(0, RESULTS);
        read = data.rows
          .filter(function (row) {
            return rank[row.cluster] < BUDGET;
          })
          .sort(nearer);
        results = read.slice(0, RESULTS);
        missed = truth.filter(function (row) {
          return rank[row.cluster] >= BUDGET;
        });
        picks = read.filter(matches).slice(0, RESULTS);
        keptOfList = results.filter(matches).length;
        reach = read.length ? read[read.length - 1].d : 1;
        scanAt = ROUTE + BUDGET * STAGGER + SCAN_GAP;
        pickAt = scanAt + SCAN_SPAN + PICK_GAP;
        missAt = pickAt + results.length * PICK_STEP + MISS_GAP;
        ends = [
          CELL_AT + CLUSTERS * CELL_STAGGER + CELL_FADE + CELL_FLASH,
          missAt + 0.4,
          MARK_SPAN +
            SCAN_GAP +
            SCAN_SPAN +
            PICK_GAP +
            picks.length * PICK_STEP +
            0.4,
        ];
      }
      function placeQuery() {
        for (var attempt = 0; attempt < EDGE_TRIES; attempt++) {
          q = [0.2 + random() * 0.6, 0.2 + random() * 0.6];
          solve();
          var found = RESULTS - missed.length;
          if (
            found >= EDGE_LEAST &&
            found <= EDGE_MOST &&
            picks.length === RESULTS &&
            keptOfList <= LIST_KEEPS
          )
            return;
        }
      }
      function label() {
        Array.prototype.forEach.call(chips, function (chip, index) {
          chip.setAttribute("aria-pressed", String(index === step));
        });
        elCount.textContent = step + 1 + " / " + STEPS.length;
        elName.textContent = STEPS[step].name;
        elText.textContent = STEPS[step].text;
      }
      function go(next) {
        step = next;
        label();
        self.started = true;
        self.clock = reduced ? ends[step] : 0;
        wake();
      }
      function stat(name, value, hit) {
        return (
          '<div class="vf-stat"><span>' +
          name +
          "</span><b" +
          (hit ? ' class="vf-hit"' : "") +
          ">" +
          value +
          "</b></div>"
        );
      }

      /* rows appear in a scattered order, and cells are drawn from left to right */
      data.rows.forEach(function (row, index) {
        row.born = ((index * 0.618034) % 1) * ROWS_SPAN;
      });
      data.centers
        .map(function (center, index) {
          return { index: index, u: center[0] };
        })
        .sort(function (a, b) {
          return a.u - b.u;
        })
        .forEach(function (entry, position) {
          cellAt[entry.index] = CELL_AT + position * CELL_STAGGER;
        });
      Array.prototype.forEach.call(chips, function (chip, index) {
        on(chip, "click", function () {
          auto = false;
          go(index);
        });
      });
      on(pick("steps-replay"), "click", function () {
        auto = true;
        go(0);
      });
      placeQuery();
      label();

      self.start = function () {
        go(0);
      };
      self.moving = function () {
        return (
          !reduced &&
          (self.clock < ends[step] + 0.2 || (auto && step < STEPS.length - 1))
        );
      };
      self.draw = function () {
        if (!view.box) return;
        var g = view.g,
          box = view.box,
          unit = view.unit,
          time = self.clock,
          i;
        function X(u) {
          return box.x + u * box.s;
        }
        function Y(v) {
          return box.y + v * box.s;
        }
        /* left alone, the figure moves to the next step once the current one has been held */
        if (
          auto &&
          !reduced &&
          step < STEPS.length - 1 &&
          time > ends[step] + HOLD
        ) {
          go(step + 1);
          time = self.clock;
        }
        var qx = X(q[0]),
          qy = Y(q[1]),
          filtering = step === 2;
        g.clearRect(0, 0, view.W, view.H);
        if (time < 0) return;

        /* cells: drawn one at a time while clustering, hairlines after that, with the ones the query reads tinted */
        var cellsNow = 0,
          clustersNow = 0;
        for (i = 0; i < data.cells.length; i++) {
          var drawn = step === 0 ? easeOut((time - cellAt[i]) / CELL_FADE) : 1;
          if (drawn <= 0) continue;
          cellsNow++;
          var readAt = ROUTE + rank[i] * STAGGER,
            isRead =
              step > 0 && rank[i] < BUDGET && (filtering || time >= readAt);
          var lit = isRead
            ? filtering
              ? 1
              : easeOut((time - readAt) / 0.3)
            : 0;
          var flash =
            step === 0
              ? drawn *
                (1 - clamp01((time - cellAt[i] - CELL_FADE) / CELL_FLASH))
              : 0;
          if (isRead) clustersNow++;
          g.beginPath();
          data.cells[i].forEach(function (point, index) {
            if (index) g.lineTo(X(point[0]), Y(point[1]));
            else g.moveTo(X(point[0]), Y(point[1]));
          });
          g.closePath();
          if (isRead || flash > 0) {
            g.globalAlpha = isRead ? 0.13 * lit : 0.16 * flash;
            g.fillStyle = ink.accent;
            g.fill();
          }
          g.globalAlpha = 0.25 * drawn;
          g.strokeStyle = ink.muted;
          g.lineWidth = 0.8;
          g.stroke();
          if (isRead || flash > 0) {
            g.globalAlpha = isRead ? 0.9 * lit : 0.6 * flash;
            g.strokeStyle = ink.accent;
            g.lineWidth = 1.3;
            g.stroke();
          }
        }

        /* the ring: everything within this distance of the query, in the clusters it reads, has been read */
        var scanFrom = filtering ? MARK_SPAN + SCAN_GAP : scanAt,
          pickFrom = filtering ? scanFrom + SCAN_SPAN + PICK_GAP : pickAt;
        var chosen = filtering ? picks : step === 1 ? results : [],
          scan = (time - scanFrom) / SCAN_SPAN;
        g.save();
        g.beginPath();
        g.rect(box.x, box.y, box.s, box.s);
        g.clip();
        if (step > 0 && scan > 0 && scan < 1) {
          g.globalAlpha = 0.8 * (1 - scan * scan * scan);
          g.strokeStyle = ink.fg;
          g.lineWidth = 1.5;
          g.beginPath();
          g.arc(qx, qy, reach * scan * box.s, 0, 6.2832);
          g.stroke();
        }
        /* rows: they appear while clustering, pop as the ring reaches them, and with the filter on the ones that
           match are colored and the rest fade back */
        var picked = {},
          isMissed = {},
          bornNow = 0,
          readNow = 0,
          skippedNow = 0,
          foundNow = 0;
        chosen.forEach(function (row, index) {
          if (time > pickFrom + index * PICK_STEP)
            picked[data.rows.indexOf(row)] =
              time - (pickFrom + index * PICK_STEP);
        });
        if (step === 1 && time > missAt)
          missed.forEach(function (row) {
            isMissed[data.rows.indexOf(row)] = time - missAt;
          });
        data.rows.forEach(function (row, index) {
          if (picked[index] !== undefined || isMissed[index] !== undefined)
            return;
          var alpha = 0.4,
            side = unit,
            match = filtering && matches(row),
            inRead = rank[row.cluster] < BUDGET;
          if (step === 0) {
            if (time < row.born) return;
            bornNow++;
            alpha = 0.4 * clamp01((time - row.born) / 0.18);
            side *= pop(time - row.born, 1.2, 0.12);
          } else if (
            inRead &&
            (filtering || time >= ROUTE + rank[row.cluster] * STAGGER)
          ) {
            var reachedAt = scanFrom + (row.d / reach) * SCAN_SPAN;
            alpha = 0.5;
            if (time > reachedAt) {
              readNow++;
              if (filtering && !match) {
                alpha = 0.16;
                skippedNow++;
              } else {
                alpha = 0.95;
                side *= pop(time - reachedAt, 1.4, 0.16);
              }
            }
          } else
            alpha = filtering
              ? 0.16
              : 0.4 - 0.24 * easeOut((time - ROUTE) / 0.4);
          g.fillStyle = ink.fg;
          if (match) {
            g.fillStyle = ink.accent;
            alpha = Math.max(alpha, inRead ? 0.9 : 0.45);
            side *= 1.15 * pop(time, 0.6, 0.15);
          }
          g.globalAlpha = alpha;
          square(g, X(row.u), Y(row.v), side);
        });
        g.restore();
        /* true neighbors the query did not reach, then the rows it returns */
        Object.keys(isMissed).forEach(function (key) {
          var row = data.rows[key],
            side = unit * 2.8 * overshoot(isMissed[key] / 0.3);
          g.globalAlpha = 1;
          g.fillStyle = ink.stage;
          square(g, X(row.u), Y(row.v), side);
          g.strokeStyle = ink.hit;
          g.lineWidth = 1.6;
          ring(g, X(row.u), Y(row.v), side);
        });
        var pickedNow = 0;
        Object.keys(picked).forEach(function (key) {
          var row = data.rows[key];
          drawHit(g, qx, qy, X(row.u), Y(row.v), unit, picked[key]);
          pickedNow++;
          readNow++;
          if (truth.indexOf(row) >= 0) foundNow++;
        });
        if (step > 0) drawQuery(g, qx, qy, unit, step === 1 ? time : 10);
        g.globalAlpha = 1;

        var html,
          done = time >= ends[step] - 0.4;
        if (step === 0)
          html = stat("Rows", bornNow) + stat("Clusters", cellsNow);
        else if (step === 1)
          html =
            stat("Clusters read", clustersNow + " of " + CLUSTERS) +
            stat("Rows compared", readNow + " of " + ROWS) +
            stat(
              "Nearest " + RESULTS + " found",
              foundNow + " of " + RESULTS,
              true,
            );
        else
          html =
            stat("Skipped by the filter", skippedNow) +
            stat("Rows compared", readNow - skippedNow + " of " + ROWS) +
            stat("Returned", pickedNow + " of " + RESULTS, true);
        var note =
          filtering && done
            ? "Filtering the " +
              RESULTS +
              " rows from step 2 would keep " +
              keptOfList +
              "."
            : "";
        if (html + note !== shown) {
          shown = html + note;
          elStats.innerHTML = html;
          elNote.textContent = note;
        }
      };
      return self;
    })();

    scene = steps;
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
      aria-label="How a vector query runs: clustering, search, and filtering"
    >
      <div className="vf-toolbar">
        <div
          className="vf-chips"
          data-part="steps-chips"
          role="group"
          aria-label="Step"
        >
          <button type="button">1 Cluster</button>
          <button type="button">2 Search</button>
          <button type="button">3 Filter</button>
        </div>
        <span className="vf-spacer" />
        <button className="vf-btn" data-part="steps-replay" type="button">
          Replay
        </button>
      </div>
      <div className="vf-split">
        <div className="vf-stage vf-still">
          <canvas
            data-part="steps-field"
            role="img"
            aria-label="A field of rows. The rows are grouped into clusters. A query reads its nearest clusters and returns the ten nearest rows in them. With a filter it returns the ten nearest rows that match."
          />
        </div>
        <div className="vf-panel">
          <div className="vf-step" aria-live="polite">
            <span className="vf-step-count" data-part="steps-count" />
            <p className="vf-step-name" data-part="steps-name" />
            <p className="vf-step-text" data-part="steps-text" />
          </div>
          <div className="vf-stats" data-part="steps-stats" />
          <p className="vf-note vf-step-note" data-part="steps-note" />
          <ul className="vf-legend">
            <li>
              <i className="vf-q" />
              Query
            </li>
            <li>
              <i className="vf-read" />
              Cluster read
            </li>
            <li>
              <i className="vf-match" />
              Matches the filter
            </li>
            <li>
              <i className="vf-hitmark" />
              Returned
            </li>
            <li>
              <i className="vf-miss" />
              Nearest row missed
            </li>
          </ul>
        </div>
      </div>
      <figcaption className="vf-caption">
        An illustration on a toy table in two dimensions. Counts are of the
        picture, not measurements.
      </figcaption>
    </figure>
  );
};
