import React from 'react'
import { afterEach, expect, it, vi } from 'vitest'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { MeetingPeopleAddButton, useMeetingPeopleActions } from './MeetingPeopleActions'
import { exactMeetingPeopleLocator } from 'src/api/meetingPeopleActions'
import { PROFILE_CHANGED_EVENT } from 'src/utils/profileScope'

const proof='a'.repeat(64), email='member@example.invalid'
const location=exactMeetingPeopleLocator(10,20,30,1000)!
const answer=(data: unknown)=>new Response(JSON.stringify({success:true,data}),{status:200})
const preview=(saved=false,ownerEmail="a@example.invalid")=>answer({scopeKey:proof,ownerEmail,participants:[{email,saved}]})
function Picker({open=true,owner='a@example.invalid',event=30}: {open?:boolean;owner?:string;event?:number}) {
  const state=useMeetingPeopleActions(open,exactMeetingPeopleLocator(10,20,event,1000),owner)
  return <div>
    <MeetingPeopleAddButton label="Fixture Member" email={email} actions={state}/>
    <MeetingPeopleAddButton label="Unverified Attendee" email="unknown@example.invalid" actions={state}/>
    {state.saved(email) && <span>Saved</span>}
  </div>
}
const button=()=>screen.queryByRole('button',{name:'Add Fixture Member to Library'})
afterEach(()=>{cleanup();vi.unstubAllGlobals()})

it('fresh native proof shows one icon; duplicate clicks are suppressed and saved entry hides Add',async()=>{
  let finish!: (r:Response)=>void
  const backend=vi.fn().mockResolvedValueOnce(preview()).mockImplementationOnce(()=>new Promise(r=>{finish=r}))
  vi.stubGlobal('fetch',backend)
  render(<Picker/>)
  expect(button()).toBeNull()
  await waitFor(()=>expect(button()).not.toBeNull())
  expect(screen.queryByRole('button',{name:'Add Unverified Attendee to Library'})).toBeNull()
  const icon=button() as HTMLButtonElement
  fireEvent.click(icon); fireEvent.click(icon)
  expect(icon.disabled).toBe(true)
  expect(backend).toHaveBeenCalledTimes(2)
  expect(backend.mock.calls[0][0]).toMatch(/meeting-action-preview$/)
  const load=JSON.parse(backend.mock.calls[0][1].body)
  expect(load).toEqual(location)
  expect(backend.mock.calls[1][0]).toMatch(/meeting-action-save$/)
  const sent=JSON.parse(backend.mock.calls[1][1].body)
  expect(sent).toEqual({location,scopeKey:proof,email})
  await act(async()=>finish(answer({scopeKey:proof,email,saved:true})))
  expect(button()).toBeNull()
  expect(screen.getByText('Saved')).toBeTruthy()
})

it('unavailable native proof and existing attendee never show Add',async()=>{
  const backend=vi.fn().mockResolvedValueOnce(new Response(null,{status:403})).mockResolvedValueOnce(preview(true))
  vi.stubGlobal('fetch',backend)
  const renderResult=render(<Picker/>)
  await waitFor(()=>expect(backend).toHaveBeenCalledTimes(1))
  expect(button()).toBeNull()
  renderResult.rerender(<Picker event={31}/>)
  await waitFor(()=>expect(screen.getByText('Saved')).toBeTruthy())
  expect(button()).toBeNull()
})

it('rejected Save hides the old proof instead of allowing unsafe retry',async()=>{
  const backend=vi.fn().mockResolvedValueOnce(preview()).mockResolvedValueOnce(new Response(null,{status:403}))
  vi.stubGlobal('fetch',backend)
  render(<Picker/>)
  await waitFor(()=>expect(button()).not.toBeNull())
  fireEvent.click(button()!)
  await waitFor(()=>expect(button()).toBeNull())
  expect(screen.queryByText('Saved')).toBeNull()
})

it('profile change drops a delayed old response even if the transport ignores abort',async()=>{
  let finish!: (r:Response)=>void
  const backend=vi.fn().mockImplementationOnce(()=>new Promise(r=>{finish=r}))
    .mockResolvedValue(new Response(null,{status:403}))
  vi.stubGlobal('fetch',backend)
  const view=render(<Picker/>)
  await waitFor(()=>expect(backend).toHaveBeenCalledTimes(1))
  await act(async()=>window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT)))
  view.rerender(<Picker owner="b@example.invalid"/>)
  await act(async()=>finish(preview()))
  expect(button()).toBeNull()
  expect(backend.mock.calls[0][1].signal.aborted).toBe(true)
})

it('closed picker, anonymous profile and non-exact IDs do not ask for proof',async()=>{
  const backend=vi.fn()
  vi.stubGlobal('fetch',backend)
  const view=render(<Picker open={false}/>)
  view.rerender(<Picker owner=""/>)
  view.rerender(<Picker event={0}/>)
  expect(button()).toBeNull()
  expect(backend).not.toHaveBeenCalled()
})

it('an in-flight success from the old account is not accepted after switch',async()=>{
  let finish!: (r:Response)=>void
  const backend=vi.fn().mockResolvedValueOnce(preview())
    .mockImplementationOnce(()=>new Promise(r=>{finish=r})).mockImplementation(async()=>preview(false,"b@example.invalid"))
  vi.stubGlobal('fetch',backend)
  const view=render(<Picker/>)
  await waitFor(()=>expect(button()).not.toBeNull())
  fireEvent.click(button()!)
  await act(async()=>window.dispatchEvent(new Event(PROFILE_CHANGED_EVENT)))
  view.rerender(<Picker owner="b@example.invalid"/>)
  await act(async()=>finish(answer({scopeKey:proof,email,saved:true})))
  await waitFor(()=>expect(button()).not.toBeNull())
  expect(screen.queryByText('Saved')).toBeNull()
  expect(backend.mock.calls[1][1].signal.aborted).toBe(true)
})

it('native preview for a different signed account never enables the visible picker',async()=>{
  const backend=vi.fn().mockResolvedValueOnce(preview(false,"b@example.invalid"))
  vi.stubGlobal('fetch',backend)
  render(<Picker/>)
  await waitFor(()=>expect(backend).toHaveBeenCalledTimes(1))
  expect(button()).toBeNull()
})
