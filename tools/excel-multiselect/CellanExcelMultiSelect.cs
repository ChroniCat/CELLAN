using System;
using System.Collections.Generic;
using System.Globalization;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Windows.Forms;
using Extensibility;
using Excel = Microsoft.Office.Interop.Excel;
using Office = Microsoft.Office.Core;

namespace Cellan.ExcelTools
{
    [ComVisible(true), Guid("486DACE0-AB54-4AC8-A998-D8E025CB5AFE"),
     ProgId("CELLAN.ExcelMultiSelect"), ClassInterface(ClassInterfaceType.AutoDispatch)]
    public sealed class MultiSelect : IDTExtensibility2, Office.IRibbonExtensibility
    {
        private Excel.Application application;
        private Excel.Range previous;
        private string previousText;
        private object previousValue;
        private bool previousFormula, writing;
        private readonly LinkedList<Edit> history = new LinkedList<Edit>();
        // The native list may have replaced a full-length value that Excel
        // refuses to set back. Never push that rejected choice onto history.
        private readonly List<Recovery> recoveries = new List<Recovery>();
        private sealed class Recovery { public Excel.Workbook Book; public Excel.Range Cell; public string Original; }
        private sealed class Edit { public Excel.Range Cell; public object Before; public string After; }

        public void OnConnection(object host, ext_ConnectMode mode, object addin, ref Array custom) {
            Connect((Excel.Application)host);
        }
        public void OnDisconnection(ext_DisconnectMode mode, ref Array custom) { Disconnect(); }
        public void OnAddInsUpdate(ref Array custom) {}
        public void OnStartupComplete(ref Array custom) { CaptureActive(); }
        public void OnBeginShutdown(ref Array custom) { Disconnect(); }

        // Public for an isolated, registration-free integration test with desktop Excel.
        public void Connect(Excel.Application excel) {
            Disconnect();
            application = excel;
            application.SheetSelectionChange += SelectionChanged;
            application.SheetActivate += SheetActivated;
            application.WorkbookOpen += BookOpened;
            application.WindowActivate += WindowActivated;
            application.WorkbookBeforeClose += BookClosing;
            application.SheetChange += Changed;
            application.SheetBeforeDoubleClick += DoubleClick;
            CaptureActive();
        }
        public void Disconnect() {
            if (application == null) return;
            application.SheetSelectionChange -= SelectionChanged;
            application.SheetActivate -= SheetActivated;
            application.WorkbookOpen -= BookOpened;
            application.WindowActivate -= WindowActivated;
            application.WorkbookBeforeClose -= BookClosing;
            application.SheetChange -= Changed;
            application.SheetBeforeDoubleClick -= DoubleClick;
            previous = null; history.Clear(); recoveries.Clear(); application = null;
        }
        public string GetCustomUI(string ribbon) {
            return "<customUI xmlns=\"http://schemas.microsoft.com/office/2009/07/customui\"><ribbon><tabs><tab idMso=\"TabData\"><group id=\"CELLANMultiPick\" label=\"CELLAN 多选\"><button id=\"CELLANPick\" label=\"选择多项\" onAction=\"ShowChoices\"/><button id=\"CELLANUndo\" label=\"撤销多选\" onAction=\"UndoChoice\"/></group></tab></tabs></ribbon></customUI>";
        }
        private void CaptureActive() {
            try { Capture(application.ActiveCell); } catch (COMException) { previous = null; }
        }
        private void BookOpened(Excel.Workbook book) { CaptureActive(); }
        private void WindowActivated(Excel.Workbook book, Excel.Window window) { CaptureActive(); }
        private void BookClosing(Excel.Workbook book, ref bool cancel) {
            // Release every RCW to a closing workbook, so a closed file can be reopened or moved.
            previous = null; history.Clear();
            recoveries.RemoveAll(r=>SameWorkbook(r.Book,book));
        }
        private void SheetActivated(object sh) { CaptureActive(); }
        private void SelectionChanged(object sh, Excel.Range target) { Capture(target); }

        private static bool IsMarked(Excel.Range target) {
            if (target == null || Convert.ToDouble(target.CountLarge) != 1) return false;
            try {
                if (target.Validation.Type != (int)Excel.XlDVType.xlValidateList) return false;
                // Only references scoped to this sheet qualify; don't evaluate arbitrary
                // user-defined names or run a formula from a similarly named workbook.
                foreach (Excel.Name name in target.Worksheet.Names) {
                    if (name.Visible) continue;
                    string local = name.Name.Substring(name.Name.LastIndexOf('!') + 1);
                    const string prefix = "_CELLAN_MultiSelect_";
                    uint ordinal;
                    if (!local.StartsWith(prefix, StringComparison.OrdinalIgnoreCase) ||
                        !uint.TryParse(local.Substring(prefix.Length), NumberStyles.None, CultureInfo.InvariantCulture, out ordinal)) continue;
                    string refers = name.RefersTo;
                    int bang = refers.LastIndexOf('!');
                    if (bang < 0 || refers.IndexOf('[') >= 0) continue;
                    string sheet = refers.Substring(1,bang-1);
                    if (sheet.StartsWith("'") && sheet.EndsWith("'"))
                        sheet = sheet.Substring(1,sheet.Length-2).Replace("''","'");
                    if (!string.Equals(sheet,target.Worksheet.Name,StringComparison.OrdinalIgnoreCase)) continue;
                    string address = refers.Substring(bang+1);
                    if (!System.Text.RegularExpressions.Regex.IsMatch(address, @"^\$?[A-Z]{1,3}\$?[1-9][0-9]{0,6}(:\$?[A-Z]{1,3}\$?[1-9][0-9]{0,6})?$",System.Text.RegularExpressions.RegexOptions.IgnoreCase)) continue;
                    if (target.Application.Intersect(target, target.Worksheet.Range[address]) != null) return true;
                }
            } catch (COMException) { }
            return false;
        }
        private static string Text(object value) { return Convert.ToString(value, CultureInfo.CurrentCulture) ?? ""; }
        private void Capture(Excel.Range cell) {
            previous=null;
            try {
                if (!IsMarked(cell)) return;
                previous=cell; previousValue=cell.Value2; previousText=Text(previousValue);
                previousFormula=Convert.ToBoolean(cell.HasFormula);
            } catch (COMException) { previous=null; }
        }
        private static bool Same(Excel.Range a,Excel.Range b) {
            return a!=null && b!=null && a.Worksheet==b.Worksheet && a.Address==b.Address;
        }
        private static List<string> Read(string s) {
            var result=new List<string>(); if (s.Length==0) return result;
            var item=new StringBuilder();
            for(int i=0;i<s.Length;i++) {
                if(s[i]=='\\' && i+1<s.Length && (s[i+1]=='\\' || s[i+1]==';')) item.Append(s[++i]);
                else if(s[i]==';') {
                    result.Add(item.ToString()); item.Clear();
                    if(i+1<s.Length && s[i+1]==' ')i++;
                } else item.Append(s[i]);
            }
            result.Add(item.ToString()); return result;
        }
        private static string Encode(IEnumerable<string> values) {
            return string.Join("; ",values.Select(s=>s.Replace("\\","\\\\").Replace(";","\\;")));
        }
        private List<string> Options(Excel.Range target) {
            string expr=target.Validation.Formula1;
            var options=new List<string>();
            var seen=new HashSet<string>(StringComparer.Ordinal);
            Action<object> add=v=>{ if (v!=null) { string s=Text(v); if(s.Length!=0 && seen.Add(s))options.Add(s); } };
            if(expr.StartsWith("=")) {
                object data=target.Worksheet.Evaluate(expr);
                var source=data as Excel.Range;
                if(source!=null) {
                    var used=application.Intersect(source,source.Worksheet.UsedRange);
                    if(used!=null) data=used.Value2; else return options;
                }
                var values=data as Array;
                if(values!=null) foreach(object v in values)add(v);
                else if(!(data is ErrorWrapper))add(data);
            } else {
                string delimiter=Text(application.International[Excel.XlApplicationInternational.xlListSeparator]);
                foreach(var v in expr.Split(new[]{delimiter},StringSplitOptions.None))add(v);
            }
            return options;
        }
        private const int CellLimit=32767;
        private static bool FitsLiteral(string text) {
            // Value2 counts the apostrophe in its limit. A full cell can be
            // sent verbatim only if it cannot be read as a number or formula.
            if(text.Length!=CellLimit)return text.Length<CellLimit;
            string label=text.TrimStart();
            return label.Length>0 && (char.IsLetter(label[0]) || char.IsSurrogatePair(label,0) ||
                (char.IsDigit(label[0]) && label.Contains("; ")));
        }

        private void Changed(object sh,Excel.Range target) {
            if(writing)return;
            try {
                if(!Same(previous,target)||previousFormula||!IsMarked(target)||Convert.ToBoolean(target.HasFormula)) {Capture(target);return;}
                object chosenValue=target.Value2;
                string chosen=Text(chosenValue);
                if(chosen.Length==0 || !target.Validation.Value){Capture(target);return;}
                var options=new HashSet<string>(Options(target),StringComparer.Ordinal);
                if(!options.Contains(chosen)){Capture(target);return;}
                var items=Read(previousText);
                if(items.Distinct().Count()!=items.Count || items.Any(s=>!options.Contains(s))) {
                    // A source change must not silently remove selections no longer offered.
                    SetValue(target,previousValue);Capture(target);
                    application.StatusBar="列表来源已更改，请双击此单元格确认新的多选值";return;
                }
                if(!items.Remove(chosen))items.Add(chosen);
                if(items.Count==0 && !target.Validation.IgnoreBlank){ SetValue(target,previousValue);Capture(target);return; }
                string encoded=Encode(items);
                if(!FitsLiteral(encoded)) {
                    // Excel has already replaced the old value with the new
                    // choice before raising SheetChange. Do not create an
                    // undo record for a rejected append.
                    SetValue(target,previousValue);
                    Capture(target);
                    application.StatusBar="CELLAN 多选：所选文字过长，已保留原选择，请减少所选项";
                    return;
                }
                Write(target,previousValue,encoded);
            } catch(Exception ex) { Capture(target); Notice(ex); }
        }
        private void SetValue(Excel.Range target,object value) {
            bool prior=writing;writing=true;
            try {
                if(value==null || (value is string && ((string)value).Length==0)) {target.ClearContents();return;}
                // Excel's text prefix preserves an ID or formula-looking label without
                // changing the number format (including unlocked cells on a protected sheet).
                string literal=value as string;
                if(literal!=null && literal.Length>CellLimit)
                    throw new InvalidOperationException("无法完整写入，请缩短多选文字");
                if(literal!=null && !FitsLiteral(literal)) {
                    // An existing value can already fill all 32767 UTF-16 units.
                    // An apostrophe prefix would truncate it. Restore as literal
                    // text without ever asking Excel to evaluate the contents.
                    // Excel parses long '=' labels even when NumberFormat is
                    // Text. Never turn such an existing literal into a formula.
                    if(literal[0]=='=' || literal[0]=='\'')
                        throw new InvalidOperationException();
                    object format=target.NumberFormat;
                    if(object.Equals(format,"@"))target.Value2=literal;
                    else {
                        target.NumberFormat="@";
                        try { target.Value2=literal; }
                        finally { target.NumberFormat=format; }
                    }
                } else target.Value2=literal!=null && literal.Length<CellLimit ? "'" + literal : value;
                if(literal!=null && !object.Equals(target.Value2,literal))
                    throw new InvalidOperationException("Excel 未保留完整多选文字");
            } catch(Exception) {
                string original=value as string;
                if(original==null || original.Length!=CellLimit || FitsLiteral(original))throw;
                if(RecoveryFor(target)==null)
                    recoveries.Add(new Recovery{Book=(Excel.Workbook)target.Worksheet.Parent,Cell=target,Original=original});
                throw new InvalidOperationException("Excel 未能还原满长原文。关闭工作簿前，请选中原单元格，点击“选择多项”复制原文。");
            } finally {writing=prior;}
        }
        private void Write(Excel.Range target,object before,string text) {
            if(Convert.ToBoolean(target.HasFormula))
                throw new InvalidOperationException("公式单元格不能使用多选窗口");
            if(!FitsLiteral(text))throw new InvalidOperationException("所选文字过长，请减少所选项");
            if(Text(target.Value2)!=text || !(target.Value2 is string))SetValue(target,text);
            if(Text(before)!=text) {
                history.AddLast(new Edit{Cell=target,Before=before,After=text});
                if(history.Count>100)history.RemoveFirst();
            }
            Capture(target);
        }
        private void DoubleClick(object sheet,Excel.Range cell,ref bool cancel) {
            if(!IsMarked(cell))return;
            cancel=true; Picker(cell);
        }
        public void ShowChoices(Office.IRibbonControl control) { Picker(application.ActiveCell); }
        private static bool SameWorkbook(Excel.Workbook a,Excel.Workbook b) {
            // The same open workbook can have more than one managed wrapper.
            IntPtr pa=Marshal.GetIUnknownForObject(a);
            try {
                IntPtr pb=Marshal.GetIUnknownForObject(b);
                try { return pa==pb; }
                finally { Marshal.Release(pb); }
            } finally { Marshal.Release(pa); }
        }
        private Recovery RecoveryFor(Excel.Range cell) {
            if(cell==null || recoveries.Count==0)return null;
            var book=(Excel.Workbook)cell.Worksheet.Parent;
            foreach(var item in recoveries) {
                if(!SameWorkbook(item.Book,book))continue;
                try { if(Same(item.Cell,cell))return item; }
                catch(COMException) { /* A different source sheet may have been deleted. */ }
            }
            return null;
        }
        private static TextBox RecoveryText(string original) {
            return new TextBox{ReadOnly=true,Multiline=true,WordWrap=false,ScrollBars=ScrollBars.Both,
                Dock=DockStyle.Fill,MaxLength=0,Text=original};
        }
        private void ShowRecoveredOriginal(Recovery pending,TextBox text,bool hasFormula) {
            string title=hasFormula
                ? "当前公式不会被更改。请按 Ctrl+C 复制原文，关闭工作簿后失效"
                : "请按 Ctrl+C 复制原文，关闭工作簿后失效";
            using(var view=new Form{Text=title,Width=510,Height=260,StartPosition=FormStartPosition.CenterScreen})
            using(var clear=new Button{Text="已复制，清除这份原文",Dock=DockStyle.Bottom,DialogResult=DialogResult.OK}) {
                view.Controls.Add(text);view.Controls.Add(clear);
                view.Shown+=(s,e)=>{text.Focus();text.SelectAll();};
                if(view.ShowDialog()==DialogResult.OK)recoveries.Remove(pending);
            }
        }
        private void Picker(Excel.Range cell) {
            try {
                bool hasFormula=cell!=null && Convert.ToBoolean(cell.HasFormula);
                var pending=RecoveryFor(cell);
                if(pending!=null) {
                    // Retrieval is read-only even when the cell has since
                    // acquired a formula or its validation was removed.
                    using(var text=RecoveryText(pending.Original))
                        ShowRecoveredOriginal(pending,text,hasFormula);
                    return;
                }
                if(!IsMarked(cell)){application.StatusBar="请先选中 CELLAN 多选验证单元格";return;}
                if(hasFormula){
                    application.StatusBar="公式单元格不能使用多选窗口，请先确认是否需要转换为普通文本";
                    return;
                }
                var old=cell.Value2;var items=Read(Text(old));
                var selected=new HashSet<string>(items,StringComparer.Ordinal);
                var choices=Options(cell);
                bool stale=selected.Count!=items.Count || selected.Except(choices,StringComparer.Ordinal).Any();
                using(var f=new Form {Text="选择多项",Width=350,Height=440,StartPosition=FormStartPosition.CenterScreen})
                using(var list=new CheckedListBox{Dock=DockStyle.Fill,CheckOnClick=true})
                using(var ok=new Button{Text=stale?"替换失效或重复项并确定":"确定",Dock=DockStyle.Bottom,DialogResult=DialogResult.OK}) {
                    foreach(string option in choices)list.Items.Add(option,selected.Contains(option));
                    f.Controls.Add(list);f.Controls.Add(ok);f.AcceptButton=ok;
                    if(f.ShowDialog()!=DialogResult.OK)return;
                    var chosen=list.CheckedItems.Cast<string>().ToArray();
                    if(chosen.Length==0 && !cell.Validation.IgnoreBlank) {application.StatusBar="此列表至少需要选中一项";return;}
                    if(Convert.ToBoolean(cell.HasFormula) || !object.Equals(cell.Value2,old) || !IsMarked(cell) || chosen.Except(Options(cell),StringComparer.Ordinal).Any()){
                        application.StatusBar="单元格或列表来源已更改，请重新选择";return;
                    }
                    Write(cell,old,Encode(chosen));
                }
            }catch(Exception ex){Notice(ex);}
        }
        public void UndoChoice(Office.IRibbonControl control) {
            try {
                if(history.Count==0)return;
                var item=history.Last.Value;
                if(!IsMarked(item.Cell)||Convert.ToBoolean(item.Cell.HasFormula)||Text(item.Cell.Value2)!=item.After){
                    history.RemoveLast();application.StatusBar="多选单元格已被更改，无法撤销";return;
                }
                SetValue(item.Cell,item.Before);history.RemoveLast();CaptureActive();
            } catch(Exception ex){Notice(ex);}
        }
        private void Notice(Exception ex){if(application!=null)application.StatusBar="CELLAN 多选："+ex.Message;}
    }
}
