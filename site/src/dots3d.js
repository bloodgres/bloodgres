/* Bloodgres 3D blood-dot engine.
 *
 * One small point-cloud renderer drives every sculpture on the site. A scene is a list of dots
 * (position, size, heat, optional facet normal) and wires between them, built from a seeded PRNG
 * so that frame 0 is identical on every load, plus an optional animate(t) hook.
 *
 * Each <figure class="dots3d" data-scene="name"> gets: perspective projection with painter's
 * depth sorting, a crimson intensity ramp with additive glow, pointer tilt and drag, scroll
 * parallax, a telemetry readout, a pause while off screen, and a still frame when the visitor
 * prefers reduced motion. No dependencies.
 */
(function () {
  "use strict";

  var TAU = Math.PI * 2;
  var scenes = Object.create(null);

  function defineScene(name, build) {
    scenes[name] = build;
  }

  // ---------------------------------------------------------------------
  // Deterministic PRNG and small geometry helpers
  // ---------------------------------------------------------------------

  function mulberry32(seed) {
    var a = seed >>> 0;
    return function () {
      a = (a + 0x6d2b79f5) | 0;
      var t = Math.imul(a ^ (a >>> 15), 1 | a);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
  }

  function norm(v) {
    var l = Math.hypot(v[0], v[1], v[2]) || 1;
    return [v[0] / l, v[1] / l, v[2] / l];
  }

  function gauss(d, width) {
    var k = d / width;
    return Math.exp(-k * k);
  }

  // Shortest signed distance between two angles.
  function angleDelta(a, b) {
    var d = (a - b) % TAU;
    if (d > Math.PI) d -= TAU;
    if (d < -Math.PI) d += TAU;
    return d;
  }

  function rotX(v, a) {
    var c = Math.cos(a), s = Math.sin(a);
    return [v[0], v[1] * c - v[2] * s, v[1] * s + v[2] * c];
  }

  function rotZ(v, a) {
    var c = Math.cos(a), s = Math.sin(a);
    return [v[0] * c - v[1] * s, v[0] * s + v[1] * c, v[2]];
  }

  function icosahedron() {
    var t = (1 + Math.sqrt(5)) / 2;
    var verts = [
      [-1, t, 0], [1, t, 0], [-1, -t, 0], [1, -t, 0],
      [0, -1, t], [0, 1, t], [0, -1, -t], [0, 1, -t],
      [t, 0, -1], [t, 0, 1], [-t, 0, -1], [-t, 0, 1]
    ].map(norm);
    var faces = [
      [0, 11, 5], [0, 5, 1], [0, 1, 7], [0, 7, 10], [0, 10, 11],
      [1, 5, 9], [5, 11, 4], [11, 10, 2], [10, 7, 6], [7, 1, 8],
      [3, 9, 4], [3, 4, 2], [3, 2, 6], [3, 6, 8], [3, 8, 9],
      [4, 9, 5], [2, 4, 11], [6, 2, 10], [8, 6, 7], [9, 8, 1]
    ];
    return { verts: verts, faces: faces };
  }

  var OCTA_VERTS = [[1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, -1, 0], [0, 0, 1], [0, 0, -1]];
  var OCTA_FACES = [
    [0, 2, 4], [2, 1, 4], [1, 3, 4], [3, 0, 4],
    [2, 0, 5], [1, 2, 5], [3, 1, 5], [0, 3, 5]
  ];

  // A geodesic sphere: every icosahedron face split into freq^2 triangles, projected to radius 1.
  function geodesic(freq) {
    var ico = icosahedron();
    var verts = [], index = Object.create(null), edges = [], seen = Object.create(null);
    function vertex(p) {
      var n = norm(p);
      var key = n[0].toFixed(4) + "," + n[1].toFixed(4) + "," + n[2].toFixed(4);
      if (!(key in index)) {
        index[key] = verts.length;
        verts.push(n);
      }
      return index[key];
    }
    function edge(a, b) {
      var key = a < b ? a + "-" + b : b + "-" + a;
      if (!seen[key]) {
        seen[key] = true;
        edges.push([a, b]);
      }
    }
    ico.faces.forEach(function (f) {
      var A = ico.verts[f[0]], B = ico.verts[f[1]], C = ico.verts[f[2]];
      var grid = [];
      for (var i = 0; i <= freq; i++) {
        grid[i] = [];
        for (var j = 0; j <= freq - i; j++) {
          var u = i / freq, v = j / freq, w = 1 - u - v;
          grid[i][j] = vertex([
            A[0] * w + B[0] * u + C[0] * v,
            A[1] * w + B[1] * u + C[1] * v,
            A[2] * w + B[2] * u + C[2] * v
          ]);
        }
      }
      for (var p = 0; p < freq; p++) {
        for (var q = 0; q < freq - p; q++) {
          edge(grid[p][q], grid[p + 1][q]);
          edge(grid[p][q], grid[p][q + 1]);
          edge(grid[p + 1][q], grid[p][q + 1]);
        }
      }
    });
    return { verts: verts, edges: edges };
  }

  // ---------------------------------------------------------------------
  // Model: what a scene builds
  // ---------------------------------------------------------------------

  function Model(seed) {
    this.rng = mulberry32(seed);
    this.pts = [];
    this.edges = [];
  }

  // Add a dot. r: size multiplier. h: heat (brightness). n: facet normal for flat shading.
  Model.prototype.dot = function (x, y, z, r, h, n) {
    this.pts.push({
      x: x, y: y, z: z,
      r: r === undefined ? 1 : r,
      h: h === undefined ? 0.7 : h,
      e: 0,
      nx: n ? n[0] : 0, ny: n ? n[1] : 0, nz: n ? n[2] : 0, lit: !!n
    });
    return this.pts.length - 1;
  };

  // Add a wire between two dots. o: opacity multiplier. hot: draw it as a glowing arc.
  Model.prototype.link = function (a, b, o, hot) {
    this.edges.push({ a: a, b: b, o: o === undefined ? 1 : o, hot: !!hot, e: 0 });
    return this.edges.length - 1;
  };

  // A faceted solid: dots laid out flat on each triangular face, brighter along the edges.
  Model.prototype.facets = function (verts, faces, center, radius, n, heat, size) {
    var self = this;
    faces.forEach(function (f) {
      var A = verts[f[0]], B = verts[f[1]], C = verts[f[2]];
      var normal = norm([A[0] + B[0] + C[0], A[1] + B[1] + C[1], A[2] + B[2] + C[2]]);
      for (var i = 0; i <= n; i++) {
        for (var j = 0; j <= n - i; j++) {
          var u = i / n, v = j / n, w = 1 - u - v;
          var rim = i === 0 || j === 0 || i + j === n;
          self.dot(
            center[0] + (A[0] * w + B[0] * u + C[0] * v) * radius,
            center[1] + (A[1] * w + B[1] * u + C[1] * v) * radius,
            center[2] + (A[2] * w + B[2] * u + C[2] * v) * radius,
            (rim ? 1.15 : 0.8) * size,
            (rim ? 1.15 : 0.82) * heat,
            normal
          );
        }
      }
    });
  };

  // ---------------------------------------------------------------------
  // Scene 1: core. A faceted crimson polyhedron, orbiting session rings, glowing arcs.
  // ---------------------------------------------------------------------

  defineScene("core", function (m) {
    var ico = icosahedron();
    m.facets(ico.verts, ico.faces, [0, 0, 0], 0.68, 7, 1, 1);

    // Wire cage just outside the facets.
    var cage = ico.verts.map(function (v) {
      return m.dot(v[0] * 0.74, v[1] * 0.74, v[2] * 0.74, 1.7, 1.5);
    });
    var done = Object.create(null);
    ico.faces.forEach(function (f) {
      [[f[0], f[1]], [f[1], f[2]], [f[2], f[0]]].forEach(function (p) {
        var key = Math.min(p[0], p[1]) + "-" + Math.max(p[0], p[1]);
        if (!done[key]) {
          done[key] = true;
          m.link(cage[p[0]], cage[p[1]], 0.85);
        }
      });
    });

    // Dense nucleus.
    for (var i = 0; i < 70; i++) {
      var d = norm([m.rng() - 0.5, m.rng() - 0.5, m.rng() - 0.5]);
      var rr = 0.05 + m.rng() * 0.17;
      m.dot(d[0] * rr, d[1] * rr, d[2] * rr, 0.9, 1.35);
    }

    // Three tilted rings of sessions orbiting the engine.
    var rings = [
      { R: 1.02, n: 96, tx: 1.18, tz: 0.22, speed: 0.34 },
      { R: 1.2, n: 112, tx: 1.42, tz: -0.62, speed: -0.25 },
      { R: 1.38, n: 128, tx: 1.02, tz: 0.95, speed: 0.17 }
    ];
    var orbiters = [];
    rings.forEach(function (ring, ri) {
      for (var k = 0; k < ring.n; k++) {
        var session = k % (ri === 0 ? 16 : ri === 1 ? 14 : 16) === 0;
        var idx = m.dot(0, 0, 0, session ? 2.1 : 0.72, session ? 1.6 : 0.55);
        orbiters.push({ idx: idx, ring: ring, a: (k / ring.n) * TAU });
      }
    });
    var sessions = orbiters.filter(function (o) { return m.pts[o.idx].r > 2; }).length;

    // Glowing arcs: partial great circles hugging the core.
    [
      { R: 0.9, tx: 0.5, tz: 0.3, from: 0.2, to: 2.3 },
      { R: 0.93, tx: -0.8, tz: 1.1, from: 2.6, to: 4.4 },
      { R: 0.88, tx: 1.9, tz: -0.4, from: 0.9, to: 2.5 },
      { R: 0.96, tx: 0.1, tz: -1.3, from: 3.9, to: 5.6 }
    ].forEach(function (arc) {
      var prev = -1, steps = 26;
      for (var s = 0; s <= steps; s++) {
        var a = arc.from + ((arc.to - arc.from) * s) / steps;
        var p = rotZ(rotX([Math.cos(a) * arc.R, 0, Math.sin(a) * arc.R], arc.tx), arc.tz);
        var end = s === 0 || s === steps;
        var idx = m.dot(p[0], p[1], p[2], end ? 1.6 : 0.45, end ? 1.5 : 0.9);
        if (prev >= 0) m.link(prev, idx, 1, true);
        prev = idx;
      }
    });

    function place(t) {
      for (var i = 0; i < orbiters.length; i++) {
        var o = orbiters[i], a = o.a + o.ring.speed * t;
        var p = rotZ(rotX([Math.cos(a) * o.ring.R, 0, Math.sin(a) * o.ring.R], o.ring.tx), o.ring.tz);
        var pt = m.pts[o.idx];
        pt.x = p[0]; pt.y = p[1]; pt.z = p[2];
      }
    }
    place(0);

    return {
      pitch: 0.3, yaw: 0.5, spin: 0.16, zoom: 1,
      animate: function (t) {
        place(t);
        var beat = 0.12 * Math.sin(t * 2.1);
        for (var i = 0; i < cage.length; i++) m.pts[cage[i]].e = beat;
      },
      telemetry: function () {
        return sessions + " SESSIONS / 1 ENGINE";
      }
    };
  });

  // ---------------------------------------------------------------------
  // Scene 2: branch-tree. One root database splitting into isolated copy-on-write branches.
  // ---------------------------------------------------------------------

  defineScene("branch-tree", function (m) {
    var root = [0, -1.02, 0], split = [0, -0.32, 0];
    var rootStart = m.pts.length;
    m.facets(OCTA_VERTS, OCTA_FACES, root, 0.3, 5, 1.05, 1.05);
    var rootEnd = m.pts.length;

    // Ground plate under the root.
    for (var g = 0; g < 150; g++) {
      var ga = m.rng() * TAU, gr = Math.sqrt(m.rng()) * 0.85;
      m.dot(Math.cos(ga) * gr, -1.38, Math.sin(ga) * gr, 0.55, 0.3);
    }

    // Trunk: the migrated template.
    var trunk = [], prev = -1;
    for (var s = 0; s <= 12; s++) {
      var ty = root[1] + 0.3 + ((split[1] - root[1] - 0.3) * s) / 12;
      var idx = m.dot(0, ty, 0, 1.25, 1.1);
      trunk.push(idx);
      if (prev >= 0) m.link(prev, idx, 0.9);
      prev = idx;
    }

    // The snapshot: a ring at the split point.
    var ring = [];
    for (var r = 0; r < 36; r++) {
      var ra = (r / 36) * TAU;
      ring.push(m.dot(Math.cos(ra) * 0.2, split[1], Math.sin(ra) * 0.2, 0.8, 1.2));
    }

    // Branches, each ending in its own crystal.
    var K = 6, branches = [];
    for (var k = 0; k < K; k++) {
      var a = (k / K) * TAU + 0.35;
      var reach = 0.86 + (k % 2) * 0.2;
      var end = [Math.cos(a) * reach, 0.5 + (k % 3) * 0.17, Math.sin(a) * reach];
      var ctrl = [end[0] * 0.18, split[1] + 0.52, end[2] * 0.18];
      var dots = [], last = trunk[trunk.length - 1], steps = 24;
      for (var q = 1; q <= steps; q++) {
        var u = q / steps, w = 1 - u;
        var bx = w * w * split[0] + 2 * w * u * ctrl[0] + u * u * end[0];
        var by = w * w * split[1] + 2 * w * u * ctrl[1] + u * u * end[1];
        var bz = w * w * split[2] + 2 * w * u * ctrl[2] + u * u * end[2];
        var id = m.dot(bx, by, bz, 1.05 - u * 0.35, 0.78);
        m.link(last, id, 0.7);
        dots.push({ idx: id, u: u });
        last = id;
      }
      var cs = m.pts.length;
      m.facets(OCTA_VERTS, OCTA_FACES, end, 0.165, 3, 0.95, 0.9);
      branches.push({ dots: dots, crystal: [cs, m.pts.length], offset: k / K });
    }

    return {
      pitch: 0.24, yaw: 0.2, spin: 0.2, zoom: 0.94, lift: 0.16,
      animate: function (t) {
        var i, live = 0;
        var cycle = (t * 0.36) % 1;
        // The root breathes; the snapshot ring fires at the start of every cycle.
        var snap = gauss(cycle, 0.09);
        for (i = rootStart; i < rootEnd; i++) m.pts[i].e = 0.08 * Math.sin(t * 1.7);
        for (i = 0; i < ring.length; i++) m.pts[ring[i]].e = snap * 0.9;
        for (i = 0; i < trunk.length; i++) m.pts[trunk[i]].e = snap * 0.4;
        branches.forEach(function (b) {
          var phase = (t * 0.36 + b.offset * 0.35) % 1;
          var head = phase * 1.5;
          for (var j = 0; j < b.dots.length; j++) {
            m.pts[b.dots[j].idx].e = gauss(b.dots[j].u - head, 0.12) * 1.25;
          }
          var flash = head > 1 ? Math.max(0, 1 - (head - 1) * 2.6) : 0;
          if (flash > 0.1) live++;
          for (var c = b.crystal[0]; c < b.crystal[1]; c++) m.pts[c].e = flash * 0.75;
        });
        this.live = live;
      },
      telemetry: function () {
        return "1 SNAPSHOT / " + K + " BRANCHES";
      }
    };
  });

  // ---------------------------------------------------------------------
  // Scene 3: shield-mesh. A geodesic security shield pierced by an encrypted tunnel.
  // ---------------------------------------------------------------------

  defineScene("shield-mesh", function (m) {
    var geo = geodesic(4);
    function shape(v) {
      var x = v[0] * 1.08, y = v[1] * 1.12, z = v[2] * 0.2;
      if (v[1] < 0) x *= 1 - 0.66 * Math.pow(-v[1], 1.45);
      if (v[1] > 0.5) y = 0.56 + (v[1] - 0.5) * 0.3;
      return [x, y + 0.08, z];
    }
    var shield = [];
    var ids = geo.verts.map(function (v) {
      var p = shape(v);
      var id = m.dot(p[0], p[1], p[2], 1.3, 1.02, norm([v[0], v[1], v[2] * 5]));
      shield.push(id);
      return id;
    });
    geo.edges.forEach(function (e) {
      m.link(ids[e[0]], ids[e[1]], 0.55);
      var A = geo.verts[e[0]], B = geo.verts[e[1]];
      for (var s = 1; s <= 2; s++) {
        var u = s / 3;
        var mid = norm([A[0] + (B[0] - A[0]) * u, A[1] + (B[1] - A[1]) * u, A[2] + (B[2] - A[2]) * u]);
        var p = shape(mid);
        shield.push(m.dot(p[0], p[1], p[2], 0.62, 0.62, norm([mid[0], mid[1], mid[2] * 5])));
      }
    });

    // The tunnel: a lattice cylinder running front to back through the boss of the shield.
    var cy = 0.1, tubeR = 0.17, rings = 21, per = 10, z0 = -1.5, z1 = 1.5;
    var tube = [];
    for (var r = 0; r < rings; r++) {
      var z = z0 + ((z1 - z0) * r) / (rings - 1);
      tube[r] = [];
      for (var k = 0; k < per; k++) {
        var a = (k / per) * TAU + r * 0.16;
        var id = m.dot(Math.cos(a) * tubeR, cy + Math.sin(a) * tubeR, z, 0.7, 0.72);
        tube[r][k] = id;
        if (k > 0) m.link(tube[r][k - 1], id, 0.4);
        if (r > 0) m.link(tube[r - 1][k], id, 0.32);
      }
      m.link(tube[r][per - 1], tube[r][0], 0.4);
    }
    // The boss: two concentric rings on the front face, where the tunnel meets the plate.
    [0.24].forEach(function (bz) {
      [[0.36, 36, 1, 1.35], [0.27, 24, 0.8, 1]].forEach(function (ring) {
        for (var b = 0; b < ring[1]; b++) {
          var ba = (b / ring[1]) * TAU;
          m.dot(Math.cos(ba) * ring[0], cy + Math.sin(ba) * ring[0], bz, ring[2], ring[3]);
        }
      });
    });
    // Records travelling through the tunnel.
    var packets = [];
    for (var p = 0; p < 7; p++) packets.push({ idx: m.dot(0, cy, 0, 1.9, 1.7), offset: p / 7 });

    function place(t) {
      for (var i = 0; i < packets.length; i++) {
        var u = (packets[i].offset + t * 0.16) % 1;
        var pt = m.pts[packets[i].idx];
        pt.z = z0 + (z1 - z0) * u;
        pt.x = Math.sin(u * 40) * 0.035;
        pt.y = cy + Math.cos(u * 34) * 0.035;
      }
    }
    place(0);

    return {
      pitch: 0.14, yaw: 0.5, spin: 0, sway: 0.26, zoom: 1.04,
      animate: function (t) {
        place(t);
        // A verification sweep runs down the face of the shield.
        var sweep = 1.3 - ((t * 0.3) % 1) * 2.6;
        for (var i = 0; i < shield.length; i++) {
          m.pts[shield[i]].e = gauss(m.pts[shield[i]].y - sweep, 0.14) * 0.85;
        }
      },
      telemetry: function () {
        return "TLS 1.3 / SCRAM-SHA-256-PLUS";
      }
    };
  });

  // ---------------------------------------------------------------------
  // Scene 4: hnsw-graph. A layered vector graph with a search pulse walking down the layers.
  // ---------------------------------------------------------------------

  defineScene("hnsw-graph", function (m) {
    var layerY = [-0.8, 0.02, 0.82], layerScale = [1.22, 0.9, 0.6];
    // Layer 0: evenly scattered nodes.
    var base = [];
    var tries = 0;
    while (base.length < 150 && tries++ < 20000) {
      var a = m.rng() * TAU, r = Math.sqrt(m.rng());
      var c = [Math.cos(a) * r, Math.sin(a) * r];
      var ok = true;
      for (var i = 0; i < base.length; i++) {
        if (Math.hypot(base[i][0] - c[0], base[i][1] - c[1]) < 0.118) { ok = false; break; }
      }
      if (ok) base.push(c);
    }
    // Upper layers keep a thinning subset of the nodes below, as HNSW does.
    var members = [[], [], []];
    base.forEach(function (_, n) {
      members[0].push(n);
      if (n % 4 === 0) members[1].push(n);
      if (n % 16 === 0) members[2].push(n);
    });

    var pointOf = [{}, {}, {}], neighbours = [{}, {}, {}], edgeOf = [{}, {}, {}];
    function pos(layer, n) {
      return [base[n][0] * layerScale[layer], layerY[layer], base[n][1] * layerScale[layer]];
    }
    members.forEach(function (list, layer) {
      list.forEach(function (n) {
        var p = pos(layer, n);
        pointOf[layer][n] = m.dot(p[0], p[1], p[2], layer === 0 ? 1 : layer === 1 ? 1.35 : 1.75,
          layer === 0 ? 0.72 : layer === 1 ? 0.95 : 1.2);
        neighbours[layer][n] = [];
      });
      // Connect every node to its nearest neighbours in the same layer.
      list.forEach(function (n) {
        var near = list
          .filter(function (o) { return o !== n; })
          .map(function (o) { return [o, Math.hypot(base[o][0] - base[n][0], base[o][1] - base[n][1])]; })
          .sort(function (x, y) { return x[1] - y[1]; })
          .slice(0, 3);
        near.forEach(function (pair) {
          var o = pair[0];
          if (neighbours[layer][n].indexOf(o) < 0) neighbours[layer][n].push(o);
          if (neighbours[layer][o].indexOf(n) < 0) neighbours[layer][o].push(n);
          var key = Math.min(n, o) + "-" + Math.max(n, o);
          if (!(key in edgeOf[layer])) {
            edgeOf[layer][key] = m.link(pointOf[layer][n], pointOf[layer][o], layer === 0 ? 0.42 : 0.62);
          }
        });
      });
      // Rim of the layer plane.
      for (var k = 0; k < 64; k++) {
        var ra = (k / 64) * TAU, R = layerScale[layer] * 1.08;
        m.dot(Math.cos(ra) * R, layerY[layer], Math.sin(ra) * R, 0.5, 0.34);
      }
    });
    // Dotted risers between a node and its copy one layer down.
    [2, 1].forEach(function (layer) {
      members[layer].forEach(function (n) {
        var top = pos(layer, n), bottom = pos(layer - 1, n);
        for (var s = 1; s <= 5; s++) {
          var u = s / 6;
          m.dot(top[0] + (bottom[0] - top[0]) * u, top[1] + (bottom[1] - top[1]) * u,
            top[2] + (bottom[2] - top[2]) * u, 0.42, 0.42);
        }
      });
    });

    // The query vector, and the greedy walk towards it.
    var query = [0.56, -0.5];
    function dist(n) { return Math.hypot(base[n][0] - query[0], base[n][1] - query[1]); }
    var current = members[2].slice().sort(function (x, y) { return dist(y) - dist(x); })[0];
    var path = [{ layer: 2, n: current }];
    for (var layer = 2; layer >= 0; layer--) {
      for (var guard = 0; guard < 40; guard++) {
        var best = current;
        neighbours[layer][current].forEach(function (o) { if (dist(o) < dist(best)) best = o; });
        if (best === current) break;
        current = best;
        path.push({ layer: layer, n: current });
      }
      if (layer > 0) path.push({ layer: layer - 1, n: current });
    }
    var topK = members[0].slice().sort(function (x, y) { return dist(x) - dist(y); }).slice(0, 5);

    var qp = [query[0] * layerScale[0], layerY[0], query[1] * layerScale[0]];
    var marker = [m.dot(qp[0], qp[1] + 0.02, qp[2], 2.3, 1.8)];
    for (var q = 0; q < 18; q++) {
      var qa = (q / 18) * TAU;
      marker.push(m.dot(qp[0] + Math.cos(qa) * 0.13, qp[1], qp[2] + Math.sin(qa) * 0.13, 0.6, 1.3));
    }
    var probe = m.dot(0, 0, 0, 2.6, 1.9);

    var hop = 0.46, hold = 2.4, total = (path.length - 1) * hop + hold;
    var state = { hopIndex: 0, layer: 2 };

    function animate(t) {
      var i, clock = t % total;
      for (i = 0; i < path.length; i++) {
        // Nodes light up as the walk reaches them and stay warm until the cycle ends.
        var reached = clock - i * hop;
        m.pts[pointOf[path[i].layer][path[i].n]].e = reached >= 0 ? 0.55 + 0.75 * Math.exp(-reached * 1.4) : 0;
      }
      var seg = Math.min(path.length - 2, Math.floor(clock / hop));
      var u = Math.min(1, clock / hop - seg);
      u = u * u * (3 - 2 * u);
      var A = pos(path[seg].layer, path[seg].n), B = pos(path[seg + 1].layer, path[seg + 1].n);
      var pr = m.pts[probe];
      pr.x = A[0] + (B[0] - A[0]) * u;
      pr.y = A[1] + (B[1] - A[1]) * u;
      pr.z = A[2] + (B[2] - A[2]) * u;
      state.hopIndex = Math.min(path.length - 1, seg + (u >= 1 ? 1 : 0) + (clock >= hop * (seg + 1) ? 1 : 0));
      state.layer = path[Math.min(path.length - 1, seg + 1)].layer;
      // At the end of the walk the nearest neighbours answer.
      var found = clock - (path.length - 1) * hop;
      for (i = 0; i < topK.length; i++) {
        if (found >= 0) m.pts[pointOf[0][topK[i]]].e = 0.9 + 0.5 * Math.sin(found * 5 - i);
        else if (topK.indexOf(path[path.length - 1].n) !== i) m.pts[pointOf[0][topK[i]]].e = 0;
      }
      var beat = 0.25 * Math.sin(t * 4);
      for (i = 0; i < marker.length; i++) m.pts[marker[i]].e = beat + (found >= 0 ? 0.4 : 0);
      state.found = found >= 0;
    }
    animate(0);

    return {
      pitch: 0.34, yaw: 0.4, spin: 0.12, zoom: 0.92,
      animate: animate,
      telemetry: function () {
        if (state.found) return "TOP-" + topK.length + " NEIGHBOURS FOUND";
        return "LAYER L" + state.layer + " / HOP " + String(state.hopIndex).padStart(2, "0") +
          "/" + String(path.length - 1).padStart(2, "0");
      }
    };
  });

  // ---------------------------------------------------------------------
  // Scene 5: page-cube. A B-tree pyramid of slotted pages inside a CLOCK buffer-pool torus.
  // ---------------------------------------------------------------------

  defineScene("page-cube", function (m) {
    // One slotted page: a slab of dots. The header row is hot, tuples fill in from the far end,
    // and the gap between them is free space.
    function page(cx, cy, cz, size, n) {
      var start = m.pts.length, half = size / 2;
      for (var i = 0; i < n; i++) {
        for (var j = 0; j < n; j++) {
          var header = i === 0, tuple = i >= n - 2, edge = i === 0 || j === 0 || i === n - 1 || j === n - 1;
          m.dot(
            cx - half + (size * j) / (n - 1), cy, cz - half + (size * i) / (n - 1),
            header ? 1.15 : tuple ? 0.95 : edge ? 0.7 : 0.5,
            header ? 1.3 : tuple ? 0.92 : edge ? 0.55 : 0.34
          );
        }
      }
      // A thin second sheet gives each page thickness.
      for (var c = 0; c < 4; c++) {
        m.dot(cx + (c % 2 ? half : -half), cy - 0.07, cz + (c < 2 ? half : -half), 0.7, 0.5);
      }
      return { range: [start, m.pts.length], anchor: m.dot(cx, cy - 0.035, cz, 0.6, 0.6) };
    }

    var rootPage = page(0, 0.86, 0, 0.36, 6);
    var inner = [], leaves = [];
    [[-1, -1], [1, -1], [-1, 1], [1, 1]].forEach(function (s) {
      var node = page(s[0] * 0.33, 0.3, s[1] * 0.33, 0.3, 5);
      m.link(rootPage.anchor, node.anchor, 0.8);
      node.children = [];
      [[-1, -1], [1, -1], [-1, 1], [1, 1]].forEach(function (c) {
        var leaf = page(s[0] * 0.39 + c[0] * 0.19, -0.3, s[1] * 0.39 + c[1] * 0.19, 0.25, 4);
        m.link(node.anchor, leaf.anchor, 0.55);
        node.children.push(leaf);
        leaves.push(leaf);
      });
      inner.push(node);
    });
    // Leaf pages are chained to their neighbours, as in a B+tree.
    leaves
      .slice()
      .sort(function (p, q) {
        var a = m.pts[p.anchor], b = m.pts[q.anchor];
        return a.z - b.z || a.x - b.x;
      })
      .forEach(function (leaf, i, sorted) {
        if (i > 0) m.link(sorted[i - 1].anchor, leaf.anchor, 0.3);
      });

    // The buffer pool: a torus of frames, an inner ring of reference bits, and the clock hand.
    var torusY = -0.3, R = 1.27, tube = 0.105, frames = 72, around = 6;
    var frameDots = [];
    for (var f = 0; f < frames; f++) {
      var fa = (f / frames) * TAU;
      for (var k = 0; k < around; k++) {
        var ka = (k / around) * TAU;
        var rr = R + Math.cos(ka) * tube;
        frameDots.push({
          idx: m.dot(Math.cos(fa) * rr, torusY + Math.sin(ka) * tube, Math.sin(fa) * rr, 0.74, 0.6),
          a: fa
        });
      }
    }
    var bits = [];
    for (var b = 0; b < 48; b++) {
      var bang = (b / 48) * TAU;
      bits.push({ idx: m.dot(Math.cos(bang) * 1.03, torusY, Math.sin(bang) * 1.03, 0.6, 0.5), a: bang });
    }
    var hand = [];
    for (var h = 0; h < 9; h++) hand.push(m.dot(0, torusY, 0, 0.95, 1.5));

    var state = { hand: 0 };
    function animate(t) {
      var i, angle = (t * 0.7) % TAU;
      state.hand = angle;
      for (i = 0; i < hand.length; i++) {
        var hr = 0.84 + (i / (hand.length - 1)) * 0.5, pt = m.pts[hand[i]];
        pt.x = Math.cos(angle) * hr;
        pt.z = Math.sin(angle) * hr;
      }
      for (i = 0; i < frameDots.length; i++) {
        var d = angleDelta(frameDots[i].a, angle);
        // Frames flare as the hand passes and cool behind it.
        m.pts[frameDots[i].idx].e = gauss(d, 0.11) * 1.1 + (d < 0 && d > -1.1 ? 0.3 * (1 + d / 1.1) : 0);
      }
      for (i = 0; i < bits.length; i++) {
        m.pts[bits[i].idx].e = angleDelta(bits[i].a, angle) < 0 && angleDelta(bits[i].a, angle) > -2.4 ? -0.3 : 0.55;
      }
      // A lookup descends root -> inner page -> leaf.
      var cycle = (t * 0.55) % 3, pick = Math.floor(t * 0.55 / 3);
      var node = inner[pick % 4], leaf = node.children[(pick * 3 + 1) % 4];
      [rootPage].concat(inner, leaves).forEach(function (pg) {
        var level = pg === rootPage ? 0 : pg === node ? 1 : pg === leaf ? 2 : -1;
        var boost = level < 0 ? 0 : gauss(cycle - level - 0.35, 0.42) * 0.95;
        for (var p = pg.range[0]; p < pg.range[1]; p++) m.pts[p].e = boost;
        m.pts[pg.anchor].e = boost;
      });
    }
    animate(0);

    return {
      pitch: 0.46, yaw: 0.6, spin: 0.14, zoom: 0.92, lift: 0.06,
      animate: animate,
      telemetry: function () {
        var frame = Math.floor((state.hand / TAU) * frames);
        return "CLOCK HAND " + String(frame).padStart(2, "0") + "/" + frames + " / 8 KIB PAGES";
      }
    };
  });

  // ---------------------------------------------------------------------
  // Scene 6: wal-helix. A streaming write-ahead-log double helix inside milestone orbits.
  // ---------------------------------------------------------------------

  defineScene("wal-helix", function (m) {
    var H = 2.5, radius = 0.34, turns = 3.4, per = 92;
    var strand = [];
    for (var s = 0; s < 2; s++) {
      for (var i = 0; i < per; i++) {
        strand.push({ idx: m.dot(0, 0, 0, 1.05, 0.95), u: i / (per - 1), side: s });
      }
    }
    // Rungs: the records joining the two strands.
    var rungs = [];
    for (var r = 0; r < 31; r++) {
      for (var k = 1; k <= 4; k++) {
        rungs.push({ idx: m.dot(0, 0, 0, 0.55, 0.5), u: r / 30, k: k / 5 });
      }
    }

    function helix(u, side, t) {
      var a = u * turns * TAU + side * Math.PI + t * 0.9;
      return [Math.cos(a) * radius, (u - 0.5) * H, Math.sin(a) * radius];
    }
    function place(t) {
      var i;
      for (i = 0; i < strand.length; i++) {
        var p = helix(strand[i].u, strand[i].side, t), pt = m.pts[strand[i].idx];
        pt.x = p[0]; pt.y = p[1]; pt.z = p[2];
        // Commit groups travel up the log.
        var wave = (strand[i].u - t * 0.22) % 1;
        if (wave < 0) wave += 1;
        pt.e = gauss(Math.min(wave, 1 - wave), 0.07) * 1.1;
      }
      for (i = 0; i < rungs.length; i++) {
        var A = helix(rungs[i].u, 0, t), B = helix(rungs[i].u, 1, t), rp = m.pts[rungs[i].idx];
        rp.x = A[0] + (B[0] - A[0]) * rungs[i].k;
        rp.y = A[1];
        rp.z = A[2] + (B[2] - A[2]) * rungs[i].k;
      }
    }

    // Orbits. The outer one carries a bead for every roadmap phase: 0 to 13 shipped, 14 next, up to 18.
    // Its dot count must be a multiple of PHASES.
    var PHASES = 19, SHIPPED = 14;
    var orbits = [
      { R: 0.82, n: 80, tx: 1.32, tz: 0.3, speed: 0.3, beads: 0 },
      { R: 1.08, n: 104, tx: 1.62, tz: -0.5, speed: -0.2, beads: 0 },
      { R: 1.36, n: 133, tx: 1.22, tz: 0.72, speed: 0.11, beads: PHASES }
    ];
    var orbiters = [], next = -1;
    orbits.forEach(function (o, oi) {
      for (var k = 0; k < o.n; k++) {
        var bead = o.beads && k % (o.n / o.beads) === 0 ? k / (o.n / o.beads) : -1;
        var satellite = !o.beads && k % 20 === 0;
        var shipped = bead >= 0 && bead < SHIPPED;
        var idx = m.dot(0, 0, 0,
          bead >= 0 ? (shipped ? 2.3 : 2.5) : satellite ? 1.6 : 0.6,
          bead >= 0 ? (shipped ? 1.6 : 0.5) : satellite ? 1.25 : 0.46 - oi * 0.04);
        if (bead === SHIPPED) next = idx;
        orbiters.push({ idx: idx, o: o, a: (k / o.n) * TAU });
      }
    });
    function orbit(t) {
      for (var i = 0; i < orbiters.length; i++) {
        var it = orbiters[i], a = it.a + it.o.speed * t;
        var p = rotZ(rotX([Math.cos(a) * it.o.R, 0, Math.sin(a) * it.o.R], it.o.tx), it.o.tz);
        var pt = m.pts[it.idx];
        pt.x = p[0]; pt.y = p[1]; pt.z = p[2];
      }
    }
    place(0);
    orbit(0);

    var state = { lsn: 0 };
    return {
      pitch: 0.2, yaw: 0.3, spin: 0.1, zoom: 0.9, roll: -0.42,
      animate: function (t) {
        place(t);
        orbit(t);
        // The next phase blinks.
        m.pts[next].e = 0.75 + 0.75 * Math.sin(t * 3.2);
        state.lsn = Math.floor(t * 8192);
      },
      telemetry: function () {
        return "PHASES " + SHIPPED + "/" + PHASES + " / LSN 0/" +
          (0x16b3740 + state.lsn).toString(16).toUpperCase();
      }
    };
  });

  // ---------------------------------------------------------------------
  // Renderer
  // ---------------------------------------------------------------------

  // Crimson ramp: venous dark red -> arterial red -> hot red -> near white.
  var RAMP = (function () {
    var stops = [[0, [52, 9, 15]], [0.42, [168, 24, 32]], [0.72, [255, 42, 60]], [1, [255, 214, 218]]];
    var out = [];
    for (var i = 0; i < 96; i++) {
      var t = i / 95, a = stops[0], b = stops[stops.length - 1];
      for (var s = 0; s < stops.length - 1; s++) {
        if (t >= stops[s][0] && t <= stops[s + 1][0]) { a = stops[s]; b = stops[s + 1]; break; }
      }
      var u = (t - a[0]) / (b[0] - a[0] || 1);
      out.push("rgb(" + Math.round(a[1][0] + (b[1][0] - a[1][0]) * u) + "," +
        Math.round(a[1][1] + (b[1][1] - a[1][1]) * u) + "," +
        Math.round(a[1][2] + (b[1][2] - a[1][2]) * u) + ")");
    }
    return out;
  })();

  var glowSprite = null;
  function getGlow() {
    if (glowSprite) return glowSprite;
    var c = document.createElement("canvas");
    c.width = c.height = 64;
    var g = c.getContext("2d");
    var grad = g.createRadialGradient(32, 32, 0, 32, 32, 32);
    grad.addColorStop(0, "rgba(255, 120, 132, 0.95)");
    grad.addColorStop(0.22, "rgba(255, 42, 60, 0.55)");
    grad.addColorStop(0.55, "rgba(190, 20, 32, 0.16)");
    grad.addColorStop(1, "rgba(120, 10, 20, 0)");
    g.fillStyle = grad;
    g.fillRect(0, 0, 64, 64);
    glowSprite = c;
    return c;
  }

  var LIGHT = norm([-0.42, 0.62, 0.66]);
  var CAMERA = 4.4;
  var motionQuery = window.matchMedia ? window.matchMedia("(prefers-reduced-motion: reduce)") : null;
  var viewports = [];

  function Viewport(figure) {
    var build = scenes[figure.getAttribute("data-scene")];
    this.figure = figure;
    this.stage = figure.querySelector(".dots3d-stage");
    this.canvas = figure.querySelector("canvas");
    this.readout = figure.querySelector("[data-telemetry]");
    this.ctx = this.canvas.getContext("2d");
    this.model = new Model(0xb100d + figure.getAttribute("data-scene").length * 7919);
    this.scene = build(this.model);
    this.n = this.model.pts.length;
    this.sx = new Float32Array(this.n);
    this.sy = new Float32Array(this.n);
    this.sz = new Float32Array(this.n);
    this.heat = new Float32Array(this.n);
    this.order = new Uint16Array(this.n);
    for (var i = 0; i < this.n; i++) this.order[i] = i;
    this.time = 0;
    this.frames = 0;
    this.last = 0;
    this.raf = 0;
    this.visible = false;
    this.w = 0;
    this.h = 0;
    this.tiltX = 0; this.tiltY = 0;         // eased pointer tilt
    this.goalX = 0; this.goalY = 0;
    this.dragYaw = 0; this.dragPitch = 0; this.velocity = 0;
    this.dragging = false;
    this.parallax = 0;
    this.readoutAt = -1;
    this.bind();
    this.resize();
    this.measure();
    this.draw();
  }

  Viewport.prototype.bind = function () {
    var self = this, stage = this.stage, px = 0, py = 0;
    stage.addEventListener("pointermove", function (ev) {
      var rect = stage.getBoundingClientRect();
      if (self.dragging) {
        self.dragYaw += (ev.clientX - px) * 0.009;
        self.dragPitch = Math.max(-0.9, Math.min(0.9, self.dragPitch + (ev.clientY - py) * 0.006));
        self.velocity = (ev.clientX - px) * 0.0016;
        px = ev.clientX; py = ev.clientY;
      } else {
        self.goalY = ((ev.clientX - rect.left) / rect.width - 0.5) * 0.7;
        self.goalX = ((ev.clientY - rect.top) / rect.height - 0.5) * 0.5;
      }
      if (!self.animated()) {
        self.tiltX = self.goalX; self.tiltY = self.goalY;
        self.draw();
      }
    });
    stage.addEventListener("pointerdown", function (ev) {
      if (ev.pointerType === "mouse" && ev.button !== 0) return;
      self.dragging = true;
      px = ev.clientX; py = ev.clientY;
      stage.classList.add("is-dragging");
      if (stage.setPointerCapture) stage.setPointerCapture(ev.pointerId);
    });
    function release() {
      self.dragging = false;
      stage.classList.remove("is-dragging");
    }
    stage.addEventListener("pointerup", release);
    stage.addEventListener("pointercancel", release);
    stage.addEventListener("pointerleave", function () {
      if (!self.dragging) { self.goalX = 0; self.goalY = 0; }
    });
    if (window.ResizeObserver) {
      new ResizeObserver(function () {
        self.resize();
        if (!self.raf) self.draw();
      }).observe(stage);
    }
  };

  Viewport.prototype.animated = function () {
    return !(motionQuery && motionQuery.matches);
  };

  Viewport.prototype.resize = function () {
    var dpr = Math.min(window.devicePixelRatio || 1, 2);
    var w = this.stage.clientWidth || 480, h = this.stage.clientHeight || 360;
    if (w === this.w && h === this.h && this.dpr === dpr) return;
    this.w = w; this.h = h; this.dpr = dpr;
    this.canvas.width = Math.round(w * dpr);
    this.canvas.height = Math.round(h * dpr);
  };

  // Scroll parallax: how far the figure sits from the middle of the window, from -1 to 1.
  Viewport.prototype.measure = function () {
    var rect = this.figure.getBoundingClientRect();
    var vh = window.innerHeight || 800;
    var k = (rect.top + rect.height / 2 - vh / 2) / vh;
    this.parallax = Math.max(-1, Math.min(1, k));
  };

  Viewport.prototype.start = function () {
    if (this.raf || !this.visible || document.hidden || !this.animated()) return;
    var self = this;
    this.last = 0;
    this.raf = requestAnimationFrame(function tick(now) {
      var dt = self.last ? Math.min(0.05, (now - self.last) / 1000) : 0;
      self.last = now;
      self.time += dt;
      self.step(dt);
      self.draw();
      self.raf = requestAnimationFrame(tick);
    });
  };

  Viewport.prototype.stop = function () {
    if (this.raf) cancelAnimationFrame(this.raf);
    this.raf = 0;
  };

  Viewport.prototype.step = function (dt) {
    var ease = 1 - Math.pow(0.0015, dt);
    this.tiltX += (this.goalX - this.tiltX) * ease;
    this.tiltY += (this.goalY - this.tiltY) * ease;
    if (!this.dragging) {
      this.dragYaw += this.velocity;
      this.velocity *= Math.pow(0.02, dt);
      this.dragPitch *= Math.pow(0.35, dt);
    }
    if (this.scene.animate) this.scene.animate(this.time);
    this.frames++;
  };

  Viewport.prototype.draw = function () {
    var ctx = this.ctx, w = this.w, h = this.h, sc = this.scene, pts = this.model.pts, n = this.n;
    var i, p;
    ctx.setTransform(this.dpr, 0, 0, this.dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);
    ctx.globalAlpha = 1;
    ctx.globalCompositeOperation = "source-over";

    var cx = w / 2, cy = h / 2 + this.parallax * -14 + (sc.lift || 0) * Math.min(w, h) * 0.4;
    var unit = Math.min(w, h);
    var scale = unit * 0.36 * (sc.zoom || 1);

    // Calibration ring and crosshair ticks.
    ctx.save();
    ctx.strokeStyle = "rgba(220, 38, 38, 0.16)";
    ctx.lineWidth = 1;
    ctx.setLineDash([2, 6]);
    ctx.beginPath();
    ctx.arc(w / 2, h / 2, unit * 0.455, 0, TAU);
    ctx.stroke();
    ctx.setLineDash([]);
    ctx.strokeStyle = "rgba(220, 38, 38, 0.3)";
    ctx.beginPath();
    for (i = 0; i < 4; i++) {
      var ta = (i / 4) * TAU;
      ctx.moveTo(w / 2 + Math.cos(ta) * unit * 0.44, h / 2 + Math.sin(ta) * unit * 0.44);
      ctx.lineTo(w / 2 + Math.cos(ta) * unit * 0.475, h / 2 + Math.sin(ta) * unit * 0.475);
    }
    ctx.stroke();
    ctx.restore();

    var sway = sc.sway ? Math.sin(this.time * 0.45) * sc.sway : 0;
    var yaw = (sc.yaw || 0) + (sc.spin || 0) * this.time + sway + this.dragYaw + this.tiltY + this.parallax * 0.5;
    var pitch = (sc.pitch || 0) + this.tiltX + this.dragPitch;
    var roll = sc.roll || 0;
    var cyaw = Math.cos(yaw), syaw = Math.sin(yaw);
    var cp = Math.cos(pitch), sp = Math.sin(pitch);
    var cr = Math.cos(roll), sr = Math.sin(roll);

    for (i = 0; i < n; i++) {
      p = pts[i];
      // Roll about z, yaw about y, pitch about x.
      var x0 = p.x * cr - p.y * sr, y0 = p.x * sr + p.y * cr;
      var x1 = x0 * cyaw + p.z * syaw, z1 = -x0 * syaw + p.z * cyaw;
      var y2 = y0 * cp - z1 * sp, z2 = y0 * sp + z1 * cp;
      var persp = CAMERA / (CAMERA - z2);
      this.sx[i] = cx + x1 * scale * persp;
      this.sy[i] = cy - y2 * scale * persp;
      this.sz[i] = z2;
      var heat = p.h;
      if (p.lit) {
        var nx0 = p.nx * cr - p.ny * sr, ny0 = p.nx * sr + p.ny * cr;
        var nx1 = nx0 * cyaw + p.nz * syaw, nz1 = -nx0 * syaw + p.nz * cyaw;
        var ny2 = ny0 * cp - nz1 * sp, nz2 = ny0 * sp + nz1 * cp;
        var lambert = nx1 * LIGHT[0] + ny2 * LIGHT[1] + nz2 * LIGHT[2];
        heat *= 0.3 + 0.95 * Math.max(0, lambert);
      }
      this.heat[i] = heat + p.e;
    }

    // Wires first, so the dots sit on top of them.
    var edges = this.model.edges;
    ctx.lineCap = "round";
    for (i = 0; i < edges.length; i++) {
      var e = edges[i];
      var depth = ((this.sz[e.a] + this.sz[e.b]) / 2 + 1.5) / 3;
      depth = depth < 0 ? 0 : depth > 1 ? 1 : depth;
      var warm = Math.max(0, (this.heat[e.a] + this.heat[e.b]) / 2 - 0.9);
      var alpha = e.o * (0.07 + 0.42 * depth) + warm * 0.3;
      if (e.hot) {
        ctx.strokeStyle = "rgba(255, 42, 60, " + Math.min(0.3, alpha * 0.5).toFixed(3) + ")";
        ctx.lineWidth = 4;
        ctx.beginPath();
        ctx.moveTo(this.sx[e.a], this.sy[e.a]);
        ctx.lineTo(this.sx[e.b], this.sy[e.b]);
        ctx.stroke();
        alpha = 0.3 + 0.7 * depth;
      }
      ctx.strokeStyle = "rgba(255, 58, 74, " + Math.min(1, alpha).toFixed(3) + ")";
      ctx.lineWidth = e.hot ? 1.4 : 1;
      ctx.beginPath();
      ctx.moveTo(this.sx[e.a], this.sy[e.a]);
      ctx.lineTo(this.sx[e.b], this.sy[e.b]);
      ctx.stroke();
    }

    // Painter's algorithm: far dots first.
    var sz = this.sz;
    this.order.sort(function (a, b) { return sz[a] - sz[b]; });

    var dotUnit = Math.max(0.85, unit / 400);
    for (i = 0; i < n; i++) {
      var id = this.order[i];
      p = pts[id];
      var d = (sz[id] + 1.5) / 3;
      d = d < 0 ? 0 : d > 1 ? 1 : d;
      var hot = this.heat[id];
      if (hot <= 0.02) continue;
      var intensity = hot * (0.34 + 0.66 * d);
      var level = Math.round(Math.min(1, intensity / 1.5) * 95);
      var rad = (0.62 + 1.5 * d) * p.r * dotUnit;
      ctx.globalAlpha = Math.min(1, (0.2 + 0.8 * d) * Math.min(1, 0.3 + hot));
      ctx.fillStyle = RAMP[level];
      ctx.beginPath();
      ctx.arc(this.sx[id], this.sy[id], rad, 0, TAU);
      ctx.fill();
    }

    // Additive glow on the hottest dots.
    ctx.globalCompositeOperation = "lighter";
    var glow = getGlow();
    for (i = 0; i < n; i++) {
      var g = this.heat[i];
      if (g < 1.05) continue;
      p = pts[i];
      var gd = (sz[i] + 1.5) / 3;
      gd = gd < 0 ? 0 : gd > 1 ? 1 : gd;
      var size = (4 + 9 * gd) * p.r * dotUnit * Math.min(1.5, g / 1.2);
      ctx.globalAlpha = Math.min(0.9, (g - 0.9) * 0.7 * (0.3 + 0.7 * gd));
      ctx.drawImage(glow, this.sx[i] - size, this.sy[i] - size, size * 2, size * 2);
    }
    ctx.globalCompositeOperation = "source-over";
    ctx.globalAlpha = 1;

    if (this.readout && (this.readoutAt < 0 || this.time - this.readoutAt > 0.2)) {
      this.readoutAt = this.time;
      var deg = Math.round((((yaw % TAU) + TAU) % TAU) * (180 / Math.PI));
      var text = String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ",") + " DOTS / ROT " +
        String(deg).padStart(3, "0") + "\u00b0";
      if (sc.telemetry) text = sc.telemetry(this.time) + " / " + text;
      this.readout.textContent = text;
    }
  };

  // ---------------------------------------------------------------------
  // Boot
  // ---------------------------------------------------------------------

  function boot() {
    var figures = document.querySelectorAll("figure.dots3d[data-scene]");
    for (var i = 0; i < figures.length; i++) {
      if (!scenes[figures[i].getAttribute("data-scene")]) continue;
      try {
        viewports.push(new Viewport(figures[i]));
      } catch (err) {
        figures[i].classList.add("dots3d-failed");
      }
    }
    if (!viewports.length) return;

    if (window.IntersectionObserver) {
      var io = new IntersectionObserver(function (entries) {
        entries.forEach(function (entry) {
          viewports.forEach(function (v) {
            if (v.figure !== entry.target) return;
            v.visible = entry.isIntersecting;
            if (v.visible) v.start(); else v.stop();
          });
        });
      }, { rootMargin: "80px 0px" });
      viewports.forEach(function (v) { io.observe(v.figure); });
    } else {
      viewports.forEach(function (v) { v.visible = true; v.start(); });
    }

    var queued = false;
    function onScroll() {
      if (queued) return;
      queued = true;
      requestAnimationFrame(function () {
        queued = false;
        viewports.forEach(function (v) {
          if (!v.visible) return;
          v.measure();
          if (!v.raf) v.draw();
        });
      });
    }
    window.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onScroll);

    document.addEventListener("visibilitychange", function () {
      viewports.forEach(function (v) { if (document.hidden) v.stop(); else v.start(); });
    });
    if (motionQuery) {
      var onMotion = function () {
        viewports.forEach(function (v) {
          if (v.animated()) v.start(); else { v.stop(); v.draw(); }
        });
      };
      if (motionQuery.addEventListener) motionQuery.addEventListener("change", onMotion);
      else if (motionQuery.addListener) motionQuery.addListener(onMotion);
    }
  }

  window.BloodDots = { scenes: Object.keys(scenes), viewports: viewports };

  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", boot);
  else boot();
})();
