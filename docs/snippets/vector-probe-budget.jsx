export const VectorProbeBudget = () => {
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
    /* Marker sides, in units of the row size. They stay small enough that ten results beside the query do not overlap. */
    var QUERY_SIDE = 3.2,
      HIT_SIDE = 1.9,
      MISS_SIDE = 2.2;
    function drawQuery(g, x, y, unit, since) {
      var landed = unit * QUERY_SIDE * overshoot(since / 0.35),
        thrown = since / 0.7;
      g.globalAlpha = 1;
      g.fillStyle = ink.stage;
      square(g, x, y, landed + 2);
      g.strokeStyle = ink.fg;
      g.lineWidth = 2;
      ring(g, x, y, landed);
      g.fillStyle = ink.fg;
      square(g, x, y, unit * 1.2);
      if (thrown < 1) {
        g.globalAlpha = 1 - thrown;
        g.lineWidth = 1;
        ring(g, x, y, unit * (4 + 22 * easeOut(thrown)));
      }
    }
    function drawHit(g, qx, qy, x, y, unit, since) {
      var grown = easeOut(since / 0.2),
        side = unit * HIT_SIDE * overshoot(since / 0.3);
      g.globalAlpha = 1;
      g.strokeStyle = ink.hit;
      g.lineWidth = 1.2;
      g.beginPath();
      g.moveTo(qx, qy);
      g.lineTo(qx + (x - qx) * grown, qy + (y - qy) * grown);
      g.stroke();
      g.fillStyle = ink.stage;
      square(g, x, y, side + 2);
      g.fillStyle = ink.hit;
      square(g, x, y, side);
    }

    /* The picture: rows, clusters, a cluster's spread as a share of the field, and results returned. Chosen by eye. */
    var PROBE_ROWS = 400,
      PROBE_CLUSTERS = 36,
      PROBE_SPREAD = 0.065,
      PROBE_GAP = 0.115,
      RESULTS = 10;
    /* The largest budget on the slider, and the budget the figure opens at. */
    var PROBE_MOST = 5,
      PROBE_OPENS = 3;
    /* A query placed for the reader sits EDGE_INSET or more from the field's edge. It finds EDGE_FOUND of its ten nearest
   rows at the opening budget, so the picture has a miss to show, at most EDGE_FIRST of them with one cluster, and all
   of them at the largest budget. A query the reader places is taken as given. */
    var EDGE_INSET = 0.3,
      EDGE_FOUND = 9,
      EDGE_FIRST = 6,
      EDGE_TRIES = 300;
    /* Recall at a budget is the share of the ten nearest rows found, averaged over CURVE_QUERIES queries spread over the
   field. */
    var CURVE_QUERIES = 400;
    /* The timeline, in seconds: the query lands at 0, clusters outline from ROUTE one every STAGGER, the ring spreads for
   SCAN_SPAN, results are picked one every STEP, and missed neighbors show after MISS_GAP. */
    var ROUTE = 0.3,
      STAGGER = 0.07,
      SCAN_GAP = 0.12,
      SCAN_SPAN = 0.6,
      PICK_GAP = 0.08,
      STEP = 0.05,
      MISS_GAP = 0.12,
      HOLD = 0.9;

    var probe = (function () {
      var canvas = pick("probe-field"),
        view = surface(canvas),
        data = table(11, PROBE_ROWS, PROBE_CLUSTERS, PROBE_SPREAD, PROBE_GAP);
      var slider = pick("probe-budget"),
        out = pick("probe-budget-out"),
        bars = pick("probe-bars");
      var elClusters = pick("probe-clusters"),
        elRows = pick("probe-rows"),
        elFound = pick("probe-found");
      var random = mulberry(4021);
      var self = { clock: -1, visible: false, started: false };
      var recallOut = pick("probe-recall");
      var budget = PROBE_OPENS,
        q = [0.5, 0.5],
        sweeping = false;
      var rank = [],
        compared = [],
        results = [],
        missed = [],
        truth = [],
        foundAt = [],
        reach = 1,
        scanAt = 0,
        pickAt = 0,
        missAt = 0,
        end = 0,
        shown = "";

      /* Works out what the query reads at this budget: clusters by distance, the rows inside the ones it reads, the ten
     nearest of those, and the true ten nearest it did not reach. */
      /* For a query at `point`, each cluster's place in the order the query reads them. */
      function ranks(point) {
        var places = [];
        data.centers
          .map(function (center, index) {
            return {
              index: index,
              d: Math.hypot(center[0] - point[0], center[1] - point[1]),
            };
          })
          .sort(function (a, b) {
            return a.d - b.d;
          })
          .forEach(function (entry, position) {
            places[entry.index] = position;
          });
        return places;
      }
      /* Recall at each budget up to PROBE_MOST, measured on this table. */
      var recall = (function () {
        var spread = mulberry(977),
          sums = [],
          m;
        for (m = 1; m <= PROBE_MOST; m++) sums[m] = 0;
        for (var n = 0; n < CURVE_QUERIES; n++) {
          var point = [
              QUERY_MARGIN + spread() * (1 - 2 * QUERY_MARGIN),
              QUERY_MARGIN + spread() * (1 - 2 * QUERY_MARGIN),
            ],
            places = ranks(point);
          var nearest = data.rows
            .map(function (row) {
              return {
                cluster: row.cluster,
                d: Math.hypot(row.u - point[0], row.v - point[1]),
              };
            })
            .sort(function (a, b) {
              return a.d - b.d;
            })
            .slice(0, RESULTS);
          for (m = 1; m <= PROBE_MOST; m++)
            sums[m] +=
              nearest.filter(function (row) {
                return places[row.cluster] < m;
              }).length / RESULTS;
        }
        return sums.map(function (sum) {
          return sum / CURVE_QUERIES;
        });
      })();
      function percent(share) {
        return (
          (share > 0.995 && share < 1 ? ">99" : Math.round(share * 100)) + "%"
        );
      }

      function solve() {
        rank = ranks(q);
        data.rows.forEach(function (row) {
          row.d = Math.hypot(row.u - q[0], row.v - q[1]);
        });
        truth = data.rows
          .slice()
          .sort(function (a, b) {
            return a.d - b.d;
          })
          .slice(0, RESULTS);
        foundAt = [];
        for (var m = 1; m <= PROBE_MOST; m++)
          foundAt[m] = truth.filter(function (row) {
            return rank[row.cluster] < m;
          }).length;
        compared = data.rows
          .filter(function (row) {
            return rank[row.cluster] < budget;
          })
          .sort(function (a, b) {
            return a.d - b.d;
          });
        results = compared.slice(0, RESULTS);
        missed = truth.filter(function (row) {
          return rank[row.cluster] >= budget;
        });
        reach = compared.length ? compared[compared.length - 1].d : 1;
        scanAt = ROUTE + budget * STAGGER + SCAN_GAP;
        pickAt = scanAt + SCAN_SPAN + PICK_GAP;
        missAt = pickAt + results.length * STEP + MISS_GAP;
        end = missAt + 0.4;
        out.textContent = budget + (budget === 1 ? " cluster" : " clusters");
        slider.value = budget;
        recallOut.textContent = percent(recall[budget]);
        Array.prototype.forEach.call(bars.children, function (bar, index) {
          bar.className = index + 1 === budget ? "vf-on" : "";
        });
      }
      function replay(from) {
        self.started = true;
        self.clock = reduced ? end : from;
        wake();
      }
      function placeQuery() {
        for (var attempt = 0; attempt < EDGE_TRIES; attempt++) {
          q = [
            EDGE_INSET + random() * (1 - 2 * EDGE_INSET),
            EDGE_INSET + random() * (1 - 2 * EDGE_INSET),
          ];
          solve();
          if (
            foundAt[budget] === EDGE_FOUND &&
            foundAt[1] <= EDGE_FIRST &&
            foundAt[PROBE_MOST] === RESULTS
          )
            return;
        }
      }

      bars.textContent = "";
      for (var m = 1; m <= PROBE_MOST; m++) {
        var bar = document.createElement("button");
        bar.type = "button";
        bar.appendChild(document.createElement("i"));
        bar.firstChild.style.height = recall[m] * 100 + "%";
        bar.title =
          m +
          (m === 1 ? " cluster: " : " clusters: ") +
          percent(recall[m]) +
          " of the nearest " +
          RESULTS +
          " found";
        bar.setAttribute("aria-label", bar.title);
        on(
          bar,
          "click",
          (function (value) {
            return function () {
              sweeping = false;
              budget = value;
              solve();
              replay(ROUTE);
            };
          })(m),
        );
        bars.appendChild(bar);
      }
      slider.max = PROBE_MOST;
      pick("probe-recall-note").textContent =
        "Share of the nearest " +
        RESULTS +
        " rows found, averaged over " +
        CURVE_QUERIES +
        " queries on this table. Click or drag in the field to move the query.";
      on(slider, "input", function () {
        sweeping = false;
        budget = Number(slider.value);
        solve();
        replay(ROUTE);
      });
      on(pick("probe-sweep"), "click", function () {
        /* with reduced motion the sweep goes straight to the budget that finds every neighbor */
        sweeping = !reduced;
        budget = 1;
        solve();
        if (reduced)
          while (foundAt[budget] < RESULTS && budget < PROBE_MOST) {
            budget++;
            solve();
          }
        replay(ROUTE);
      });
      on(pick("probe-new"), "click", function () {
        sweeping = false;
        budget = PROBE_OPENS;
        placeQuery();
        replay(0);
      });
      draggable(
        view,
        canvas,
        function (point) {
          sweeping = false;
          q = point;
          solve();
          self.clock = end;
          wake();
        },
        function () {
          replay(ROUTE);
        },
      );
      placeQuery();

      self.start = function () {
        replay(0);
      };
      self.moving = function () {
        return !reduced && (sweeping || self.clock < end + HOLD + 0.2);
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
        /* a sweep reads one more cluster each time the picture has settled, until every neighbor is found */
        if (sweeping && time > end + HOLD) {
          if (foundAt[budget] < RESULTS && budget < PROBE_MOST) {
            budget++;
            solve();
            replay(ROUTE);
            time = self.clock;
          } else sweeping = false;
        }
        var qx = X(q[0]),
          qy = Y(q[1]),
          routing = time >= ROUTE;
        g.clearRect(0, 0, view.W, view.H);

        /* cells: every one a hairline, the ones read tinted and outlined in turn */
        for (i = 0; i < data.cells.length; i++) {
          var readAt = ROUTE + rank[i] * STAGGER,
            read = rank[i] < budget && time >= readAt,
            shownCell = read ? easeOut((time - readAt) / 0.3) : 0;
          g.beginPath();
          data.cells[i].forEach(function (point, index) {
            if (index) g.lineTo(X(point[0]), Y(point[1]));
            else g.moveTo(X(point[0]), Y(point[1]));
          });
          g.closePath();
          if (read) {
            g.globalAlpha = 0.13 * shownCell;
            g.fillStyle = ink.accent;
            g.fill();
          }
          g.globalAlpha = read ? 0.25 + 0.65 * shownCell : 0.25;
          g.strokeStyle = read ? ink.accent : ink.muted;
          g.lineWidth = read ? 1.3 : 0.8;
          g.stroke();
        }
        /* the ring: everything within this distance of the query has been compared */
        var scan = (time - scanAt) / SCAN_SPAN;
        g.save();
        g.beginPath();
        g.rect(box.x, box.y, box.s, box.s);
        g.clip();
        if (scan > 0 && scan < 1) {
          g.globalAlpha = 0.8 * (1 - scan * scan * scan);
          g.strokeStyle = ink.fg;
          g.lineWidth = 1.5;
          g.beginPath();
          g.arc(qx, qy, reach * scan * box.s, 0, 6.2832);
          g.stroke();
        }
        /* rows: the ones in clusters the query reads pop as the ring reaches them, the rest fade back */
        var comparedNow = 0,
          picked = {},
          isMissed = {};
        results.forEach(function (row, index) {
          if (time > pickAt + index * STEP)
            picked[data.rows.indexOf(row)] = time - (pickAt + index * STEP);
        });
        if (time > missAt)
          missed.forEach(function (row) {
            isMissed[data.rows.indexOf(row)] = time - missAt;
          });
        g.fillStyle = ink.fg;
        data.rows.forEach(function (row, index) {
          if (picked[index] !== undefined || isMissed[index] !== undefined)
            return;
          var alpha = 0.4,
            side = unit;
          if (routing) {
            if (
              rank[row.cluster] < budget &&
              time >= ROUTE + rank[row.cluster] * STAGGER
            ) {
              var reachedAt = scanAt + (row.d / reach) * SCAN_SPAN;
              alpha = 0.5;
              if (time > reachedAt) {
                alpha = 0.95;
                side *= pop(time - reachedAt, 1.4, 0.16);
                comparedNow++;
              }
            } else alpha = 0.4 - 0.16 * easeOut((time - ROUTE) / 0.4);
          }
          g.globalAlpha = alpha;
          square(g, X(row.u), Y(row.v), side);
        });
        g.restore();
        /* true neighbors the query did not reach, then the rows it returns */
        Object.keys(isMissed).forEach(function (key) {
          var row = data.rows[key],
            side = unit * MISS_SIDE * overshoot(isMissed[key] / 0.3);
          g.globalAlpha = 1;
          g.fillStyle = ink.stage;
          square(g, X(row.u), Y(row.v), side);
          g.strokeStyle = ink.hit;
          g.lineWidth = 1.4;
          ring(g, X(row.u), Y(row.v), side);
        });
        var pickedCount = 0,
          foundNow = 0;
        Object.keys(picked).forEach(function (key) {
          var row = data.rows[key];
          drawHit(g, qx, qy, X(row.u), Y(row.v), unit, picked[key]);
          pickedCount++;
          comparedNow++;
          if (truth.indexOf(row) >= 0) foundNow++;
        });
        if (time >= 0) drawQuery(g, qx, qy, unit, time);
        g.globalAlpha = 1;

        var clustersNow = 0;
        for (i = 0; i < PROBE_CLUSTERS; i++)
          if (rank[i] < budget && time >= ROUTE + rank[i] * STAGGER)
            clustersNow++;
        var text = clustersNow + "|" + comparedNow + "|" + foundNow;
        if (text !== shown) {
          shown = text;
          elClusters.textContent = clustersNow + " of " + PROBE_CLUSTERS;
          elRows.textContent = comparedNow + " of " + PROBE_ROWS;
          elFound.textContent = foundNow + " of " + RESULTS;
        }
      };
      return self;
    })();

    scene = probe;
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
      aria-label="How much of the index a query reads at each probe budget"
    >
      <div className="vf-split">
        <div className="vf-stage">
          <canvas
            data-part="probe-field"
            role="img"
            aria-label="A field of rows grouped into clusters. The query reads its nearest clusters and returns the ten nearest rows inside them. True neighbors in clusters it did not read are missed."
          />
        </div>
        <div className="vf-panel">
          <div className="vf-stats">
            <div className="vf-stat">
              <span>Clusters read</span>
              <b data-part="probe-clusters" />
            </div>
            <div className="vf-stat">
              <span>Rows compared</span>
              <b data-part="probe-rows" />
            </div>
            <div className="vf-stat">
              <span>Nearest 10 found</span>
              <b className="vf-hit" data-part="probe-found" />
            </div>
          </div>
          <div className="vf-ctl">
            <div className="vf-ctl-head">
              <span>Probe budget</span>
              <output data-part="probe-budget-out" />
            </div>
            <input
              type="range"
              data-part="probe-budget"
              aria-label="Probe budget"
              min="1"
              max="5"
              step="1"
              defaultValue="3"
            />
          </div>
          <div className="vf-ctl">
            <div className="vf-ctl-head">
              <span>Recall at each budget</span>
              <output data-part="probe-recall" />
            </div>
            <div
              className="vf-bars"
              data-part="probe-bars"
              role="group"
              aria-label="Recall at each budget, averaged over queries on this table"
            />
            <p className="vf-note" data-part="probe-recall-note" />
          </div>
          <div className="vf-actions">
            <button className="vf-btn" data-part="probe-sweep" type="button">
              Play sweep
            </button>
            <button className="vf-btn" data-part="probe-new" type="button">
              New query
            </button>
          </div>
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
