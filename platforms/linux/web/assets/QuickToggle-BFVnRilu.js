import{c as u,j as n,b2 as p,z as x}from"./index-D-BSbB3o.js";/**
 * @license lucide-react v1.72.0 - ISC
 *
 * This source code is licensed under the ISC license.
 * See the LICENSE file in the root directory of this source tree.
 */const t={name:"plus",size:24,node:[["path",{d:"M5 12h14",key:"1ays0h"}],["path",{d:"M12 5v14",key:"s699le"}]]};t.node;const h=u(t);function d({checked:a,onChange:o,disabled:e=!1,label:s="",title:c="",ariaLabel:r=""}){const i=r||c||`${s||"状态"}${a?"（已启用）":"（已停用）"}`;return n.jsxs("label",{className:x("inline-flex items-center gap-2 select-none",e?"cursor-not-allowed opacity-60":"cursor-pointer"),title:c,children:[n.jsx(p,{checked:!!a,onCheckedChange:l=>!e&&o&&o(l),disabled:e,"aria-label":i}),s&&n.jsx("span",{className:"text-xs font-medium text-foreground",children:s})]})}export{h as P,d as Q};
