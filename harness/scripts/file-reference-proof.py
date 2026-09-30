"""Isolated upload/provider/history/file-access proof. Run after building saturn:
SATURN_BIN=/absolute/path/to/saturn python3 harness/scripts/file-reference-proof.py
No provider credentials or external network traffic are used.
"""
import hashlib, http.server, json, os, pathlib, socket, subprocess, tempfile, threading, time, urllib.error, urllib.request

REPO = pathlib.Path(__file__).resolve().parents[2]
RUNTIME = pathlib.Path(os.environ.get('SATURN_BIN', REPO/'saturn/target/debug/saturn')).resolve()
class Provider(http.server.BaseHTTPRequestHandler):
    requests=[]
    tool_filename=None
    call_next=False
    responses=[]
    def log_message(self,*args): pass
    def do_POST(self):
        size=int(self.headers.get('content-length','0'))
        body=json.loads(self.rfile.read(size))
        Provider.requests.append(body)
        if 'data:audio/mid;base64,' in json.dumps(body):
            code=400; data=json.dumps({'error':{'message':'unsupported MIME type audio/mid'}}).encode(); kind='application/json'
        elif Provider.call_next and Provider.tool_filename:
            code=200
            Provider.call_next=False
            item={'type':'function_call','call_id':'call_proof_01','name':'read_upload',
                  'arguments':json.dumps({'filename':Provider.tool_filename})}
            data=('event: response.output_item.added\ndata: '+json.dumps({'type':'response.output_item.added','output_index':0,'item':item})+'\n\n'+
                  'event: response.function_call_arguments.delta\ndata: '+json.dumps({'type':'response.function_call_arguments.delta','output_index':0,'delta':item['arguments']})+'\n\n'+
                  'event: response.completed\ndata: '+json.dumps({'type':'response.completed','response':
                {'id':'r_tool','status':'completed','model':body.get('model','gpt-5.2'),'output':[item]}})+'\n\n').encode()
            kind='text/event-stream'
        else:
            code=200
            data=(b'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"continued after fallback"}\n\n'
                  b'event: response.completed\ndata: {"type":"response.completed","response":{"id":"r1","status":"completed","model":"gpt-5.2","output":[]}}\n\n')
            kind='text/event-stream'
        Provider.responses.append((code, data[:500].decode(errors='replace')))
        self.send_response(code); self.send_header('Content-Type',kind); self.send_header('Content-Length',str(len(data))); self.end_headers(); self.wfile.write(data)

def port():
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p

def main():
    provider=http.server.ThreadingHTTPServer(('127.0.0.1',port()),Provider)
    threading.Thread(target=provider.serve_forever,daemon=True).start()
    with tempfile.TemporaryDirectory(prefix='saturn296-') as d:
        wd=pathlib.Path(d); (wd/'data/uploads').mkdir(parents=True)
        api_port=port()
        (wd/'saturn.toml').write_text(f'''[api]
host = "127.0.0.1"
port = {api_port}
[database]
path = "data/saturn.db"
[uploads]
dir = "data/uploads"
[workspace]
enabled = false
[dispatcher]
poll_interval_ms = 50
max_concurrent = 2
idle_timeout_secs = 86400
[models.fake_resp]
adapter = "openai_resp"
model_name = "gpt-5.2"
endpoint = "http://127.0.0.1:{provider.server_port}/"
api_key_env = "PROOF_KEY"
[models.fake_resp_alt]
adapter = "openai_resp"
model_name = "gpt-4o"
endpoint = "http://127.0.0.1:{provider.server_port}/"
api_key_env = "PROOF_KEY"
[models.fake_resp_text]
adapter = "openai_resp"
model_name = "o3-mini"
endpoint = "http://127.0.0.1:{provider.server_port}/"
api_key_env = "PROOF_KEY"
[tiers]
cheap = "fake_resp"
normal = "fake_resp"
powerful = "fake_resp"
''')
        env={k:v for k,v in os.environ.items() if not k.startswith('SATURN_')}
        env.update(SATURN_SESSION__SECRET='proof296-session-key-0000000000000000000',SATURN_CREDENTIALS__KEY='proof296-cred-key-000000000000000000000',PROOF_KEY='not-real')
        assert RUNTIME.is_file(), f'build saturn first: {RUNTIME}'
        with (wd/'runtime.log').open('w') as log:
            proc=subprocess.Popen([RUNTIME],cwd=wd,env=env,stdout=log,stderr=subprocess.STDOUT)
            try:
                root=f'http://127.0.0.1:{api_port}/api/v1'; cookie=None
                def call(method,route,data=None,ctype='application/json',auth=True):
                    headers={}
                    if auth and cookie: headers['Cookie']=cookie
                    if data is not None: headers['Content-Type']=ctype
                    if isinstance(data,dict): data=json.dumps(data).encode()
                    request=urllib.request.Request(root+route,data=data,method=method,headers=headers)
                    return urllib.request.urlopen(request)
                for _ in range(150):
                    if proc.poll() is not None: raise AssertionError(f'runtime exited {proc.returncode}: {(wd/"runtime.log").read_text()[-5000:]}')
                    try:
                        cookie=call('POST','/login',{'display_name':'proof296'}).headers['Set-Cookie'].split(';')[0];break
                    except urllib.error.HTTPError as e:
                        if e.code != 503: raise
                    except urllib.error.URLError: pass
                    time.sleep(.1)
                else: raise AssertionError('runtime startup timeout '+(wd/'runtime.log').read_text()[-5000:])
                agent=json.load(call('POST','/agents',{'title':'FileProof','model':'fake_resp'}))['id']
                def upload(name,data):
                    boundary='proof296-boundary'; payload=(f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="{name}"\r\nContent-Type: application/octet-stream\r\n\r\n'.encode()+data+f'\r\n--{boundary}--\r\n'.encode())
                    result=json.load(call('POST','/files',payload,f'multipart/form-data; boundary={boundary}'))
                    path=result['path'];filename=pathlib.Path(path).name
                    assert pathlib.Path(wd/path).read_bytes()==data
                    assert call('GET',f'/files/{filename}').read()==data
                    try: call('GET',f'/files/{filename}',auth=False)
                    except urllib.error.HTTPError as e: assert e.code==401
                    else: raise AssertionError('unauthed access succeeded')
                    return path,filename
                midi=b'MThd\0\0\0\x06\0\x01\0\x01\0\x60MTrk\0\0\0\x04\0\xff\x2f\0'
                unknown=b'unknown type, but valid UTF8'
                png=(REPO/'saturn/tests/fixtures/deepseek_image/one_pixel.png').read_bytes()
                pdf=(REPO/'saturn/tests/fixtures/anthropic_attachments/minimal.pdf').read_bytes()
                cases=[('score.mid',midi),('mystery.zzzx',unknown),('known.png',png),('paper.pdf',pdf)]
                filenames={}
                for name,data in cases:
                    path,filename=upload(name,data)
                    filenames[name]=filename
                    target=len(Provider.requests)+1
                    call('POST',f'/agents/{agent}/inbox',{'payload':'Inspect attached file','attachments':[str(wd/path)]})
                    for _ in range(150):
                        if len(Provider.requests)>=target: break
                        time.sleep(.1)
                    assert len(Provider.requests)>=target, (name,(wd/'runtime.log').read_text()[-2500:])
                    req=Provider.requests[-1]; serialized=json.dumps(req)
                    if name.endswith('.png'):
                        assert 'input_image' in serialized and 'image/png;base64' in serialized, serialized[-1500:]
                    elif name.endswith('.pdf'):
                        assert 'input_file' in serialized and 'data:application/pdf;base64,' in serialized, serialized[-1500:]
                    else:
                        assert filename in serialized and str((wd/path).resolve()) in serialized, serialized[-1500:]
                        assert 'file_data' not in serialized and 'input_file' not in serialized, serialized[-1500:]
                    print('INITIAL',name,hashlib.sha256(data).hexdigest(), 'provider_parts', ['input_file' if name.endswith('.pdf') else 'input_image' if name.endswith('.png') else 'reference'])
                call('PUT',f'/agents/{agent}',{'model':'fake_resp_alt'})
                target=len(Provider.requests)+1
                call('POST',f'/agents/{agent}/inbox',{'payload':'continue after model switch'})
                for _ in range(150):
                    if len(Provider.requests)>=target: break
                    time.sleep(.1)
                assert len(Provider.requests)>=target, (wd/'runtime.log').read_text()[-2500:]
                req=Provider.requests[-1]; serialized=json.dumps(req)
                assert req['model']=='gpt-4o' and filenames['score.mid'] in serialized and filenames['mystery.zzzx'] in serialized,serialized[-2500:]
                assert 'audio/mid;base64' not in serialized and 'file_data' not in serialized
                history=json.load(call('GET',f'/agents/{agent}/history'))
                assert filenames['score.mid'] in json.dumps(history) and filenames['mystery.zzzx'] in json.dumps(history)
                try: call('GET','/files/../saturn.db')
                except urllib.error.HTTPError as e: assert e.code!=200
                else: raise AssertionError('private path exposed')
                print('REPLAY',req['model'],'retained markers',filenames['score.mid'] in serialized,filenames['mystery.zzzx'] in serialized)
                Provider.tool_filename=filenames['score.mid']
                Provider.call_next=True
                before=len(Provider.requests)
                call('POST',f'/agents/{agent}/inbox',{'payload':'tool delivery check'})
                for _ in range(150):
                    if len(Provider.requests)>=before+2:break
                    time.sleep(.1)
                assert len(Provider.requests)>=before+2, ('requests='+str(len(Provider.requests)-before)+' response='+str(Provider.responses[-1])+' last='+str(Provider.requests[-1].get('input',[]))[-700:]+(wd/'runtime.log').read_text()[-12000:])
                toolreq=Provider.requests[-1]
                toolbody=json.dumps(toolreq)
                assert 'function_call_output' in toolbody and filenames['score.mid'] in toolbody
                assert 'file_data' not in toolbody and 'audio/mid;base64' not in toolbody
                assert str((wd/'data/uploads'/filenames['score.mid']).resolve()) in toolbody
                print('TOOL', 'read_upload',Provider.tool_filename,'reference+path on provider next request')
                h=json.load(call('GET',f'/agents/{agent}/history'))
                assert any(e.get('from') == 'self' and str((wd/'data/uploads'/filenames['score.mid']).resolve()) in str(e.get('content')) for e in h)
                before=len(Provider.requests)
                call('POST',f'/agents/{agent}/inbox',{'payload':'after tool replay'})
                for _ in range(150):
                    if len(Provider.requests)>=before+1:break
                    time.sleep(.1)
                assert len(Provider.requests)>=before+1 and str((wd/'data/uploads'/filenames['score.mid']).resolve()) in json.dumps(Provider.requests[-1]), ('new='+str(len(Provider.requests)-before)+' last='+json.dumps(Provider.requests[-1])[-1700:]+(wd/'runtime.log').read_text()[-1500:])
                print('TOOL_REPLAY', 'retained path on subsequent turn')
                Provider.tool_filename=filenames['known.png']
                Provider.call_next=True
                before=len(Provider.requests)
                call('POST',f'/agents/{agent}/inbox',{'payload':'vision tool check'})
                for _ in range(150):
                    if len(Provider.requests)>=before+2:break
                    time.sleep(.1)
                assert len(Provider.requests)>=before+2
                vision_tool=json.dumps(Provider.requests[-1])
                assert 'function_call_output' in vision_tool and 'input_image' in vision_tool
                assert 'image/png;base64,' in vision_tool
                history=json.load(call('GET',f'/agents/{agent}/history'))
                png_path=str((wd/'data/uploads'/filenames['known.png']).resolve())
                neutral=[str(e.get('content')) for e in history if e.get('from')=='self' and png_path in str(e.get('content'))]
                assert neutral and all("this model can't" not in row and 'vision-capable' not in row for row in neutral), neutral
                before=len(Provider.requests)
                call('POST',f'/agents/{agent}/inbox',{'payload':'vision tool replay'})
                for _ in range(150):
                    if len(Provider.requests)>=before+1:break
                    time.sleep(.1)
                assert len(Provider.requests)>=before+1
                replay=json.dumps(Provider.requests[-1])
                neutral_marker=f'[File: {filenames["known.png"]} (image/png) at {png_path}]'
                assert neutral_marker in replay and 'this model can\'t see images' not in replay
                print('VISION_TOOL_REPLAY','gpt-4o native input_image then neutral path on replay')
                call('PUT',f'/agents/{agent}',{'model':'fake_resp_text'})
                target=len(Provider.requests)+1
                call('POST',f'/agents/{agent}/inbox',{'payload':'image to text-only model','attachments':[str(wd/'data/uploads'/filenames['known.png'])]})
                for _ in range(150):
                    if len(Provider.requests)>=target:break
                    time.sleep(.1)
                assert len(Provider.requests)>=target
                text_only=json.dumps(Provider.requests[-1])
                assert Provider.requests[-1]['model']=='o3-mini'
                assert neutral_marker in text_only
                assert 'input_image' not in text_only
                print('MODEL_CAPABILITY', 'o3-mini image referenced, no input_image')
                print('BOUNDARY unauth=401 private!=200 exact-bytes all, requests=',len(Provider.requests))
            finally:
                proc.terminate()
                try:proc.wait(timeout=5)
                except subprocess.TimeoutExpired:proc.kill();proc.wait()
                if proc.returncode not in (0, -15):
                    print('RUNTIME_LOG_TAIL', (wd/'runtime.log').read_text()[-1200:])
    provider.shutdown()
if __name__=='__main__':main()
