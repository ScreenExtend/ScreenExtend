// The client page's string table. The server embeds static/i18n/en.json into the page as
// `SE_I18N` before this file loads, so text is in place on first paint with no fetch.
//
//   seT('error.disconnected')                -> the string, or the key itself when it is missing
//   seT('join.footer', { link: 'x' })        -> {name} placeholders filled; unknown ones kept
//   seFill(el, 'join.footer', { link: aEl }) -> the same, where a value may be a DOM node
//   applyI18n(root)                          -> fills [data-i18n] and [data-i18n-attr] under root
//
// Markup: data-i18n="key" sets the element's text. A child carrying data-i18n-slot="name"
// is kept and placed where {name} is in the string (a link inside a sentence).
// data-i18n-attr="title:key;aria-label:key2" sets attributes.
//
// Same legacy contract as input.js and audio.js: plain ES5, one shared scope.
(function (root) {
    'use strict';
    var hasOwn = Object.prototype.hasOwnProperty;
    var table = root.SE_I18N && typeof root.SE_I18N === 'object' ? root.SE_I18N : {};
    var PLACEHOLDER = /\{(\w+)\}/g;

    function lookup(key) {
        var node = table;
        var parts = String(key).split('.');
        for (var i = 0; i < parts.length; i++) {
            if (!node || typeof node !== 'object' || !hasOwn.call(node, parts[i])) return null;
            node = node[parts[i]];
        }
        return typeof node === 'string' ? node : null;
    }

    function seT(key, vars) {
        var s = lookup(key);
        if (s === null) return String(key);
        if (!vars) return s;
        return s.replace(PLACEHOLDER, function (m, name) {
            return hasOwn.call(vars, name) ? String(vars[name]) : m;
        });
    }

    function seFill(el, key, parts) {
        var s = lookup(key);
        if (s === null) s = String(key);
        while (el.firstChild) el.removeChild(el.firstChild);
        var doc = el.ownerDocument || root.document;
        var last = 0;
        var m;
        PLACEHOLDER.lastIndex = 0;
        while ((m = PLACEHOLDER.exec(s)) !== null) {
            if (m.index > last) el.appendChild(doc.createTextNode(s.slice(last, m.index)));
            var v = parts && hasOwn.call(parts, m[1]) ? parts[m[1]] : m[0];
            el.appendChild(v && typeof v === 'object' ? v : doc.createTextNode(String(v)));
            last = m.index + m[0].length;
        }
        if (last < s.length) el.appendChild(doc.createTextNode(s.slice(last)));
    }

    function fillOne(el) {
        var key = el.getAttribute('data-i18n');
        if (key) {
            var slots = null;
            for (var c = el.firstChild; c; c = c.nextSibling) {
                var name = c.nodeType === 1 ? c.getAttribute('data-i18n-slot') : null;
                if (name) (slots || (slots = {}))[name] = c;
            }
            if (slots) seFill(el, key, slots);
            else el.textContent = seT(key);
        }
        var attrs = el.getAttribute('data-i18n-attr');
        if (attrs) {
            var pairs = attrs.split(';');
            for (var i = 0; i < pairs.length; i++) {
                var at = pairs[i].indexOf(':');
                if (at > 0) el.setAttribute(pairs[i].slice(0, at).trim(), seT(pairs[i].slice(at + 1).trim()));
            }
        }
    }

    function applyI18n(scope) {
        var top = scope || root.document;
        if (!top) return;
        if (top.getAttribute) fillOne(top);
        var els = top.querySelectorAll('[data-i18n],[data-i18n-attr]');
        for (var i = 0; i < els.length; i++) fillOne(els[i]);
    }

    root.seT = seT;
    root.seFill = seFill;
    root.applyI18n = applyI18n;
})(this);
